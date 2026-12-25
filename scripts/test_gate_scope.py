"""Unit tests for scripts/gate_scope.py."""

from __future__ import annotations

import json
import re
import subprocess
import sys
import unittest
from difflib import unified_diff
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import gate_scope  # noqa: E402


class TestGateScope(unittest.TestCase):
    def test_package_lock_version_locations(self) -> None:
        path = "apps/launcher/package-lock.json"
        root_diff = [
            '@@ -1,9 +1,9 @@', ' {', '   "name": "footnote-launcher",',
            '-  "version": "0.30.0",', '+  "version": "0.31.0",',
            '   "lockfileVersion": 3,', '   "requires": true,', '   "packages": {',
            '     "": {', '       "name": "footnote-launcher",',
            '-      "version": "0.30.0",', '+      "version": "0.31.0",',
        ]
        dep_diff = [
            '@@ -100,4 +100,4 @@', '     "node_modules/example": {',
            '-      "version": "1.0.0",', '+      "version": "1.0.1",',
            '       "resolved": "example"',
        ]
        self.assertEqual(gate_scope.classify([path], {path: root_diff})["mode"], "release-prep")
        self.assertEqual(gate_scope.classify([path], {path: dep_diff})["mode"], "full")
        lock = (Path(__file__).parent.parent / path).read_text(encoding="utf-8")
        version = json.loads(lock)["version"]
        for updated in (lock.replace(f'"version": "{version}"', '"version": "9.9.9"', 2),
                        lock.replace(f'      "version": "{version}"', '      "version": "9.9.9"', 1)):
            diff = list(unified_diff(lock.splitlines(), updated.splitlines(), fromfile="a/lock", tofile="b/lock", n=3))
            self.assertEqual(gate_scope.classify([path], {path: diff})["mode"], "release-prep")
        unknown = ['@@ -90,3 +90,3 @@', '     "other": {',
                   '-      "version": "1.0.0",', '+      "version": "1.0.1",']
        self.assertEqual(gate_scope.classify([path], {path: unknown})["mode"], "full")

    def test_scoped_downgrade_never_stamps(self) -> None:
        script = (Path(__file__).parent / "check.sh").read_text(encoding="utf-8")
        block = script[script.index('if [[ $REQ_MODE == "fast" ]]'):script.index("printf 'check.sh: mode=")]
        stamp = script[script.index("stamp_passed() {"):script.index('\nif [[ $MODE == "docs" ]]')]
        for requested, initial, expected in (("scoped", "full", "rust-scoped:1:0"),
                                             ("scoped", "rust-scoped", "rust-scoped:0:1"),
                                             ("auto", "full", "full:0:1")):
            shell = ('tmpdir=$(mktemp -d); trap \'rm -rf "$tmpdir"\' EXIT\n'
                     'git() { if [[ $1 == status ]]; then return 0; '
                     'elif [[ $1 == rev-parse && $2 == HEAD* ]]; then echo tree; '
                     'else echo "$tmpdir"; fi; }\n'
                     f'REQ_MODE={requested}; MODE={initial}; GATE_SKIPPED=0\n'
                     + block + stamp + '\nstamp_passed\nprintf "%s:%s:" "$MODE" "$GATE_SKIPPED"\n'
                     + '[[ -f "$tmpdir/footnote-gate-passed" ]] && echo 1 || echo 0\n')
            result = subprocess.run(["bash", "-s"], input=shell.encode(), capture_output=True, check=False)
            self.assertEqual(result.returncode, 0, result.stderr.decode())
            self.assertEqual(result.stdout.decode().strip(), expected)

    def test_launcher_rust_case_handles_darwin_and_unknown_os(self) -> None:
        script = (Path(__file__).parent / "check.sh").read_text(encoding="utf-8")
        case_blocks = re.findall(r'case "\$\(uname -s\)" in.*?esac', script, flags=re.S)
        self.assertEqual(len(case_blocks), 2, "expected both launcher-only and aux uname case blocks in check.sh")
        stamp = script[script.index("stamp_passed() {"):script.index('\nif [[ $MODE == "docs" ]]')]

        for idx, case_block in enumerate(case_blocks):
            for os_name, expect_ran, expect_skipped, expect_stamped in (
                ("Darwin", "1", "0", "1"),
                ("FreeBSD", "0", "1", "0"),
            ):
                shell = (
                    'tmpdir=$(mktemp -d); trap \'rm -rf "$tmpdir"\' EXIT\n'
                    'aux_log="$tmpdir/aux.log"\n'
                    'GATE_SKIPPED=0; RAN=0\n'
                    f'uname() {{ echo "{os_name}"; }}\n'
                    'launcher_cargo() { RAN=1; }\n'
                    'git() { if [[ $1 == status ]]; then return 0; '
                    'elif [[ $1 == rev-parse && $2 == HEAD* ]]; then echo tree; '
                    'else echo "$tmpdir"; fi; }\n'
                    + case_block + "\n"
                    + 'if [[ -f "$aux_log.skipped" ]]; then GATE_SKIPPED=1; rm -f "$aux_log.skipped"; fi\n'
                    + stamp + "\n"
                    + 'stamp_passed\n'
                    + 'printf "%s:%s:" "$RAN" "$GATE_SKIPPED"\n'
                    + '[[ -f "$tmpdir/footnote-gate-passed" ]] && echo 1 || echo 0\n'
                )
                result = subprocess.run(["bash", "-s"], input=shell.encode(), capture_output=True, check=False)
                self.assertEqual(result.returncode, 0, result.stderr.decode())
                self.assertEqual(
                    result.stdout.decode().strip(),
                    f"{expect_ran}:{expect_skipped}:{expect_stamped}",
                    f"block={idx} os={os_name}",
                )

    def test_docs_only_and_compiled_markdown_rejection(self) -> None:
        self.assertEqual(gate_scope.classify(["README.md", "docs/VERSIONING.md"])["mode"], "docs")
        self.assertNotEqual(gate_scope.classify(["rules/lean/LEAN-B.md"])["mode"], "docs")
        self.assertNotEqual(gate_scope.classify(["skills/foo/SKILL.md"])["mode"], "docs")
        self.assertEqual(gate_scope.classify(["rules/lean/LEAN-B.md"])["mode"], "rust-scoped")
        self.assertIn("footnote", gate_scope.classify(["skills/foo/SKILL.md"])["changed_packages"])

    def test_release_prep_positive_version_only_diffs(self) -> None:
        paths = [
            "CHANGELOG.md",
            "Cargo.toml",
            "Cargo.lock",
            "apps/launcher/package.json",
            "apps/launcher/package-lock.json",
            "apps/launcher/src-tauri/Cargo.toml",
            "apps/launcher/src-tauri/Cargo.lock",
            "apps/launcher/src-tauri/tauri.conf.json",
            "docs/wiki/Home.md",
        ]
        diffs = {
            "Cargo.toml": [
                "diff --git a/Cargo.toml b/Cargo.toml",
                "@@ -10,3 +10,3 @@",
                " [workspace.package]",
                '-version = "0.30.0"',
                '+version = "0.31.0"',
            ],
            "Cargo.lock": [
                "@@ -100,4 +100,4 @@",
                " [[package]]",
                ' name = "footnote"',
                '-version = "0.30.0"',
                '+version = "0.31.0"',
            ],
            "apps/launcher/package.json": [
                "@@ -1,4 +1,4 @@",
                '-  "version": "0.30.0",',
                '+  "version": "0.31.0",',
            ],
            "apps/launcher/package-lock.json": [
                "@@ -1,4 +1,4 @@",
                " {",
                '-  "version": "0.30.0",',
                '+  "version": "0.31.0",',
            ],
            "apps/launcher/src-tauri/Cargo.toml": [
                "@@ -1,4 +1,4 @@",
                " [package]",
                '-version = "0.30.0"',
                '+version = "0.31.0"',
            ],
            "apps/launcher/src-tauri/Cargo.lock": [
                "@@ -50,4 +50,4 @@",
                " [[package]]",
                ' name = "footnote-launcher"',
                '-version = "0.30.0"',
                '+version = "0.31.0"',
            ],
            "apps/launcher/src-tauri/tauri.conf.json": [
                "@@ -1,4 +1,4 @@",
                '-  "version": "0.30.0",',
                '+  "version": "0.31.0",',
            ],
        }
        plan = gate_scope.classify(paths, manifest_diffs=diffs)
        self.assertEqual(plan["mode"], "release-prep")
        self.assertFalse(plan["run_rust"])
        self.assertFalse(plan["run_launcher"])

    def test_release_prep_rejects_dep_addition_and_missing_diff(self) -> None:
        dep_diff = {
            "Cargo.toml": [
                "@@ -10,4 +10,5 @@",
                " [workspace.package]",
                '-version = "0.30.0"',
                '+version = "0.31.0"',
                '+foo = "1.0"',
            ]
        }
        self.assertEqual(gate_scope.classify(["Cargo.toml", "CHANGELOG.md"], manifest_diffs=dep_diff)["mode"], "full")

        dep_section_diff = {
            "Cargo.toml": [
                "@@ -40,4 +40,4 @@",
                " [workspace.dependencies]",
                '-version = "1.0.0"',
                '+version = "1.0.1"',
            ]
        }
        self.assertEqual(
            gate_scope.classify(["Cargo.toml"], manifest_diffs=dep_section_diff)["mode"],
            "full",
        )

        foreign_lock_diff = {
            "Cargo.lock": [
                "@@ -100,4 +100,4 @@",
                " [[package]]",
                ' name = "serde"',
                '-version = "1.0.100"',
                '+version = "1.0.101"',
            ]
        }
        self.assertEqual(gate_scope.classify(["Cargo.lock"], manifest_diffs=foreign_lock_diff)["mode"], "full")

        # Ambiguous section/package attribution (header outside -U3 context) must fail closed to full.
        ambiguous_dep_diff = {
            "Cargo.toml": [
                "@@ -85,7 +85,7 @@",
                ' serde = "1.0"',
                ' tokio = "1.0"',
                ' anyhow = "1.0"',
                '-version = "1.0.0"',
                '+version = "1.0.1"',
                ' clap = "4.0"',
                ' tracing = "0.1"',
                ' uuid = "1.0"',
            ]
        }
        self.assertEqual(
            gate_scope.classify(["Cargo.toml"], manifest_diffs=ambiguous_dep_diff)["mode"],
            "full",
        )

        ambiguous_lock_diff = {
            "Cargo.lock": [
                "@@ -104,5 +104,5 @@",
                ' source = "registry+https://github.com/rust-lang/crates.io-index"',
                ' checksum = "abc123"',
                ' dependencies = [',
                '-version = "0.30.0"',
                '+version = "0.31.0"',
                ' ]',
            ]
        }
        self.assertEqual(
            gate_scope.classify(["Cargo.lock"], manifest_diffs=ambiguous_lock_diff)["mode"],
            "full",
        )

        # Missing or empty manifest diff must fail closed to full.
        self.assertEqual(gate_scope.classify(["Cargo.toml"], manifest_diffs=None)["mode"], "full")
        self.assertEqual(gate_scope.classify(["Cargo.toml"], manifest_diffs={"Cargo.toml": []})["mode"], "full")

    def test_python_only_and_exclusions(self) -> None:
        plan = gate_scope.classify(["scripts/release_local.py", "scripts/test_release_local.py", "docs/VERSIONING.md"])
        self.assertEqual(plan["mode"], "python-only")
        self.assertTrue(plan["run_python"])
        self.assertFalse(plan["run_rust"])
        self.assertFalse(plan["run_launcher"])

        # Gate/CI scripts escalate to full.
        for path in ("scripts/_common.py", "scripts/check.sh", "scripts/gate_scope.py", "scripts/pre_push.py", ".gitlab-ci.yml", ".githooks/pre-push", "scripts/lint-baseline.json"):
            self.assertEqual(gate_scope.classify([path])["mode"], "full", f"{path} must escalate to full")

        # Launcher lint script routes to launcher-only, not python-only.
        self.assertEqual(gate_scope.classify(["scripts/lint_launcher.mjs"])["mode"], "launcher-only")

    def test_launcher_only(self) -> None:
        plan = gate_scope.classify(["apps/launcher/src/App.jsx", "site/build.mjs", "README.md"])
        self.assertEqual(plan["mode"], "launcher-only")
        self.assertTrue(plan["run_launcher"])
        self.assertFalse(plan["run_rust"])

    def test_rust_scoped_encryption_and_release_check(self) -> None:
        lib_plan = gate_scope.classify(["crates/library/src/pdf.rs"])
        self.assertEqual(lib_plan["mode"], "rust-scoped")
        self.assertTrue(lib_plan["run_rust"])
        self.assertFalse(lib_plan["run_launcher"])
        self.assertFalse(lib_plan["run_encryption"])
        self.assertTrue(lib_plan["run_release_check"])
        self.assertEqual(lib_plan["changed_packages"], ["footnote-library"])

        mem_plan = gate_scope.classify(["crates/memory/src/lib.rs"])
        self.assertTrue(mem_plan["run_encryption"])
        self.assertEqual(mem_plan["changed_packages"], ["footnote-memory"])

        test_only = gate_scope.classify(["tests/cli_suite/find.rs", "crates/code/tests/sync.rs"])
        self.assertEqual(test_only["mode"], "rust-scoped")
        self.assertFalse(test_only["run_release_check"])
        self.assertEqual(test_only["changed_packages"], ["footnote", "footnote-code"])

        mixed_ui = gate_scope.classify(["crates/code/src/lib.rs", "apps/launcher/src/Code.jsx"])
        self.assertEqual(mixed_ui["mode"], "rust-scoped")
        self.assertTrue(mixed_ui["run_launcher"])

    def test_empty_and_missing_origin_main_fall_back_to_full(self) -> None:
        self.assertEqual(gate_scope.classify([])["mode"], "full")
        fail = subprocess.CompletedProcess(args=["git"], returncode=1, stdout="", stderr="no origin/main")
        with mock.patch.object(gate_scope, "_git", return_value=fail):
            self.assertEqual(gate_scope.detect_from_git(Path("."), base="origin/main")["mode"], "full")

    def test_format_shell_env_uses_lf_only(self) -> None:
        text = gate_scope.format_shell_env(gate_scope.classify(["scripts/flow.py"]))
        self.assertNotIn("\r", text)
        self.assertIn("MODE=python-only\n", text)
        self.assertIn("RUN_RUST=0\n", text)


if __name__ == "__main__":
    unittest.main()
