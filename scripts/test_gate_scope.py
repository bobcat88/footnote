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

    def test_alt_feature_passes_follow_the_dependency_graph(self) -> None:
        everything = list(gate_scope.ALT_FEATURE_PASSES)
        for paths, expected in (
            (["crates/library/src/pdf.rs"], ["library"]),
            (["crates/code/src/lib.rs", "README.md"], ["code"]),
            (["crates/memory/src/lib.rs", "crates/library/src/pdf.rs"], ["library", "memory"]),
            (["crates/sqlcipher-rust/src/lib.rs"], []),
            (["crates/code/tests/sync.rs"], []),
            (["crates/core/src/lib.rs"], everything),
            (["crates/prose-lint/src/engine.rs"], everything),
            (["crates/fellowship/src/lib.rs"], everything),
        ):
            self.assertEqual(gate_scope.classify(paths)["alt_features"], expected, paths)

    def test_alt_feature_passes_fail_closed(self) -> None:
        everything = list(gate_scope.ALT_FEATURE_PASSES)
        narrow = "crates/code/src/lib.rs"
        for other in ("src/app.rs", "tests/mcp.rs", "rules/lean/LEAN-B.md", "crates/code/Cargo.toml",
                      "crates/code/build.rs", "crates/new-crate/src/lib.rs", "crates/gguf-runtime/src/abi.rs",
                      "tools/extract.py", "scripts/flow.py", "Cargo.lock"):
            self.assertEqual(gate_scope.classify([narrow, other])["alt_features"], everything, other)
        self.assertEqual(gate_scope.alt_feature_passes([]), everything)
        self.assertEqual(gate_scope.classify([])["alt_features"], everything)

    @unittest.skipIf(sys.version_info < (3, 11), "tomllib needs Python 3.11")
    def test_crate_alt_passes_match_the_manifests(self) -> None:
        import tomllib

        root = Path(__file__).resolve().parent.parent

        def load(path: Path) -> dict:
            return tomllib.loads(path.read_text(encoding="utf-8"))

        manifests = {m["package"]["name"]: m for m in map(load, root.glob("crates/*/Cargo.toml"))}

        def internal_deps(manifest: dict) -> set[str]:
            tables = [manifest, *manifest.get("target", {}).values()]
            return {name for t in tables for kind in ("dependencies", "build-dependencies")
                    for name in t.get(kind, {}) if name in manifests}

        footnote = load(root / "Cargo.toml")
        optional = {name for name, spec in footnote["dependencies"].items()
                    if isinstance(spec, dict) and spec.get("optional")}
        always = [n for n in internal_deps(footnote) if n not in optional]
        roots = {"library": "footnote-library", "memory": "footnote-memory", "code": "footnote-code", "none": None}
        self.assertEqual(tuple(roots), gate_scope.ALT_FEATURE_PASSES)
        compiled: dict[str, set[str]] = {}
        for name, dep in roots.items():
            todo = always + ([dep] if dep else [])
            seen: set[str] = set()
            while todo:
                crate = todo.pop()
                if crate not in seen:
                    seen.add(crate)
                    todo.extend(internal_deps(manifests[crate]))
            compiled[name] = seen
        members = {d: p for d, p in gate_scope.CRATE_DIR_TO_PACKAGE.items() if p in manifests}
        self.assertEqual(set(gate_scope.CRATE_ALT_PASSES), set(members))
        for crate_dir, package in members.items():
            expected = tuple(n for n in gate_scope.ALT_FEATURE_PASSES if package in compiled[n])
            self.assertEqual(gate_scope.CRATE_ALT_PASSES[crate_dir], expected, crate_dir)

    def test_release_check_skips_only_paths_outside_the_root_build(self) -> None:
        test_path = "crates/code/tests/sync.rs"
        for outside in ("scripts/flow.py", "apps/launcher/src/App.jsx", "site/build.mjs", "scripts/lint_launcher.mjs"):
            self.assertFalse(gate_scope.classify([test_path, outside])["run_release_check"], outside)
        for inside in ("src/app.rs", "tools/extract.py", "rules/lean/LEAN-B.md", "build.rs", "unknown.bin",
                       "crates/code/Cargo.toml", "litellm_bundled.json"):
            self.assertTrue(gate_scope.classify([test_path, inside])["run_release_check"], inside)

    def test_check_sh_runs_the_selected_alt_passes(self) -> None:
        script = (Path(__file__).parent / "check.sh").read_text(encoding="utf-8")
        start = script.index("  for alt in ${ALT_FEATURES//,/ }; do")
        loop = script[start:script.index("\n  done\n", start) + len("\n  done\n")]
        base = "cargo clippy --locked -p footnote --all-targets --no-default-features"
        for value, status, expected in (
            ("code,none", 0, [f"{base} --features code -- -D warnings", f"{base} -- -D warnings"]),
            ("", 0, []),
            ("bogus", 2, []),
        ):
            shell = f'set -euo pipefail\ncargo_retry() {{ echo "$*"; }}\nALT_FEATURES="{value}"\n{loop}'
            result = subprocess.run(["bash", "-s"], input=shell.encode(), capture_output=True, check=False)
            self.assertEqual(result.returncode, status, result.stderr.decode())
            self.assertEqual(result.stdout.decode().splitlines(), expected, value)

    def test_full_mode_keeps_every_feature_pass(self) -> None:
        script = (Path(__file__).parent / "check.sh").read_text(encoding="utf-8")
        start = script.index("cargo_retry cargo clippy --locked --workspace --all-targets -- -D warnings\n")
        full = script[start:script.index("\nelse\n", start)]
        for flags in ("--no-default-features --features library", "--no-default-features --features memory",
                      "--no-default-features --features code", "--features encryption", "--no-default-features"):
            self.assertIn(f"--workspace --all-targets {flags} -- -D warnings", full)
        self.assertNotIn("ALT_FEATURES", full)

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
        self.assertIn("ALT_FEATURES=\n", text)


if __name__ == "__main__":
    unittest.main()
