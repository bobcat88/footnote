"""Unit tests for scripts/gate_scope.py."""

from __future__ import annotations

import json
import os
import re
import subprocess
import sys
import tempfile
import unittest
from difflib import unified_diff
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import gate_scope  # noqa: E402

CHECK_SH = (Path(__file__).parent / "check.sh").read_text(encoding="utf-8")
# check.sh with git faked: a clean tree named "tree", and the common git dir is $tmpdir.
FAKE_GIT = (
    'set -euo pipefail\n'
    'tmpdir=$(mktemp -d); trap \'rm -rf "$tmpdir"\' EXIT\n'
    'git() { if [[ $1 == status ]]; then return 0; '
    'elif [[ $1 == rev-parse && $2 == HEAD* ]]; then echo tree; else echo "$tmpdir"; fi; }\n'
)


def stamp_block() -> str:
    return CHECK_SH[CHECK_SH.index("# >>> gate stamp"):CHECK_SH.index("# <<< gate stamp")]


def run_bash(shell: str, cwd: Path | None = None) -> subprocess.CompletedProcess[bytes]:
    env = {k: v for k, v in os.environ.items() if k != "FOOTNOTE_SKIP_LOG"}
    return subprocess.run(["bash", "-s"], input=shell.encode(), capture_output=True, check=False, cwd=cwd, env=env, timeout=60)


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
        for requested, initial, expected in (("scoped", "full", "rust-scoped:1:0"),
                                             ("scoped", "rust-scoped", "rust-scoped:0:1"),
                                             ("auto", "full", "full:0:1")):
            shell = (FAKE_GIT + f'REQ_MODE={requested}; MODE={initial}\n' + stamp_block()
                     + 'STRICT=0; gate_snapshot\n' + block + '\nstamp_passed\nprintf "%s:%s:" "$MODE" "$GATE_SKIPPED"\n'
                     + '[[ -f "$tmpdir/footnote-gate-passed" ]] && echo 1 || echo 0\n')
            result = run_bash(shell)
            self.assertEqual(result.returncode, 0, result.stderr.decode())
            self.assertEqual(result.stdout.decode().strip(), expected)

    def test_launcher_rust_case_handles_darwin_and_unknown_os(self) -> None:
        script = (Path(__file__).parent / "check.sh").read_text(encoding="utf-8")
        case_blocks = [b for b in re.findall(r'case "\$\(uname -s\)" in.*?esac', script, flags=re.S) if "launcher_cargo" in b]
        self.assertEqual(len(case_blocks), 2, "expected both launcher-only and aux uname case blocks in check.sh")

        for idx, case_block in enumerate(case_blocks):
            for os_name, expect_ran, expect_skipped, expect_stamped in (
                ("Darwin", "1", "0", "1"),
                ("FreeBSD", "0", "1", "0"),
            ):
                shell = (
                    FAKE_GIT + stamp_block() +
                    'aux_log="$tmpdir/aux.log"\n'
                    'STRICT=0; RAN=0; MODE=full; gate_snapshot\n'
                    'launcher_changed() { return 0; }\n'
                    f'uname() {{ echo "{os_name}"; }}\n'
                    'launcher_cargo() { RAN=1; }\n'
                    + case_block + "\n"
                    + 'collect_skips "$aux_log"\n'
                    + 'stamp_passed\n'
                    + 'printf "%s:%s:" "$RAN" "$GATE_SKIPPED"\n'
                    + '[[ -f "$tmpdir/footnote-gate-passed" ]] && echo 1 || echo 0\n'
                )
                result = run_bash(shell)
                self.assertEqual(result.returncode, 0, result.stderr.decode())
                self.assertEqual(
                    result.stdout.decode().strip(),
                    f"{expect_ran}:{expect_skipped}:{expect_stamped}",
                    f"block={idx} os={os_name}",
                )

    def test_docs_only_and_compiled_markdown_rejection(self) -> None:
        self.assertEqual(gate_scope.classify(["CHANGELOG.md", "docs/VERSIONING.md"])["mode"], "docs")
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
        plan = gate_scope.classify(["apps/launcher/src/App.jsx", "site/build.mjs", "CHANGELOG.md"])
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
            (["crates/code/src/lib.rs", "CHANGELOG.md"], ["code"]),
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

    def test_compiled_inputs_outside_crates_are_rust_affecting(self) -> None:
        for path, package in (
            ("tools/extract.py", "footnote-library"),
            ("README.md", "footnote-core"),
            ("SECURITY.md", "footnote-core"),
            ("docs/benchmarks/search-745-lang-verification.json", "footnote-search"),
            ("docs/benchmarks/memory-scale-baseline.json", "footnote-memory"),
            ("bench/datasets/fr_en_memory_eval_v1.json", "footnote-memory"),
            ("bench/datasets/fr_en_memory_eval_v1.sha256.json", "footnote-memory"),
            # Path rules only: neither file has to exist (search-740-cascade.json was deleted in wave 8).
            ("docs/benchmarks/search-740-cascade.json", "footnote-search"),
            ("bench/datasets/memory-hook-prompts/dataset.json", "footnote"),
            ("scripts/testdata/golden.sig", "footnote"),
        ):
            with self.subTest(path=path):
                plan = gate_scope.classify([path])
                self.assertEqual(plan["mode"], "rust-scoped")
                self.assertTrue(plan["run_rust"])
                self.assertTrue(plan["run_release_check"])
                self.assertIn(package, plan["changed_packages"])
                self.assertFalse(gate_scope.is_docs_only([path]))
                self.assertFalse(gate_scope.is_python_only([path, "scripts/flow.py"]))
                self.assertEqual(gate_scope.classify([path, "CHANGELOG.md"])["mode"], "rust-scoped")

    def test_checked_docs_run_the_python_checks(self) -> None:
        for path in ("docs/ARCHITECTURE.md", "docs/gitlab-ci.hosted-backup.yml", "docs/wiki/Home.md",
                     "docs/wiki/images/x.png"):
            with self.subTest(path=path):
                plan = gate_scope.classify([path])
                self.assertEqual(plan["mode"], "python-only")
                self.assertTrue(plan["run_python"])
                self.assertFalse(plan["run_rust"])
                self.assertFalse(gate_scope.is_docs_only([path]))
        # They are prose for the Rust build: they add no release check or alternate-feature pass.
        mixed = gate_scope.classify(["crates/code/src/lib.rs", "docs/wiki/Code.md"])
        self.assertEqual(mixed["alt_features"], ["code"])
        self.assertFalse(gate_scope.classify(["crates/code/tests/sync.rs", "docs/wiki/Code.md"])["run_release_check"])
        self.assertEqual(gate_scope.classify(["apps/launcher/src/App.jsx", "docs/wiki/Home.md"])["mode"], "launcher-only")

    def test_ffi_and_llama_passes(self) -> None:
        for paths, ffi, llama in (
            (["crates/gguf-runtime/src/abi.rs"], True, False),
            (["crates/lang-cpp/src/lib.rs"], True, False),
            (["crates/search/src/encoder.rs"], True, True),
            (["src/models.rs"], False, True),
            (["crates/library/src/pdf.rs"], False, False),
            (["scripts/flow.py"], False, False),
            (["Cargo.lock"], True, True),
        ):
            with self.subTest(paths=paths):
                plan = gate_scope.classify(paths)
                self.assertEqual((plan["run_ffi"], plan["run_llama"]), (ffi, llama))
        text = gate_scope.format_shell_env(gate_scope.classify(["crates/lang-cpp/src/lib.rs"]))
        self.assertIn("RUN_FFI=1\n", text)
        self.assertIn("RUN_LLAMA=0\n", text)

    def test_check_sh_covers_ffi_crates_and_llama(self) -> None:
        for crate in ("gguf-runtime", "lang-cpp"):
            manifest = f"--manifest-path crates/{crate}/Cargo.toml"
            self.assertIn(f"cargo clippy --locked {manifest} --all-targets -- -D warnings", CHECK_SH)
            self.assertIn(f"cargo test --locked {manifest} --no-fail-fast", CHECK_SH)
        for feature in ("llama", "gpu-module"):
            self.assertIn(f"cargo clippy --locked --workspace --all-targets --features {feature} -- -D warnings", CHECK_SH)
        self.assertNotIn("--features vulkan", CHECK_SH)

    def test_nextest_limits_only_large_windows_hosts_without_an_override(self) -> None:
        block = CHECK_SH[CHECK_SH.index("USE_NEXTEST=0"):CHECK_SH.index("NEXTEST_CFG=")]
        for host, cpus, override, expected in (("MINGW64_NT", 24, "", "12"), ("MSYS_NT", 8, "", ""),
                                               ("Linux", 24, "", ""), ("MINGW64_NT", 24, "16", "16")):
            shell = f"""set -eu
unset FOOTNOTE_USE_CARGO_TEST
NUMBER_OF_PROCESSORS={cpus}
NEXTEST_TEST_THREADS={override}
uname() {{ echo {host}; }}
cargo() {{ :; }}
{block}
echo "$USE_NEXTEST,$NEXTEST_TEST_THREADS"
"""
            result = run_bash(shell)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout.decode().strip(), f"1,{expected}")

    def test_encryption_tests_are_all_selected(self) -> None:
        start = CHECK_SH.index("    step encryption-tests")
        nextest = CHECK_SH[start:CHECK_SH.index("\n  fi\n", start)]
        self.assertIn("--test memory_crate_suite", nextest)
        self.assertIn("test(keyed_connection_waits_for_busy_timeout_under_lock)", nextest)
        fallback = CHECK_SH[CHECK_SH.index("    step encryption-tests", start + 1):CHECK_SH.index("\nstep_end\n")]
        for wanted in ("store::tests::chunk_tests::", "store::tests::existing_encrypted_",
                       "keyed_connection_waits_for_busy_timeout_under_lock",
                       "-p footnote-memory --features encryption --lib --test memory_crate_suite",
                       "-p footnote --features encryption --test sqlcipher_rust --test personal_cli"):
            self.assertIn(wanted, fallback)
        # The filters name modules that exist.
        tests = (Path(__file__).parent.parent / "crates/search/src/store/tests.rs").read_text(encoding="utf-8")
        self.assertIn("mod chunk_tests", tests)
        self.assertIn("fn existing_encrypted_", tests)

    def test_format_shell_env_uses_lf_only(self) -> None:
        text = gate_scope.format_shell_env(gate_scope.classify(["scripts/flow.py"]))
        self.assertNotIn("\r", text)
        self.assertIn("MODE=python-only\n", text)
        self.assertIn("RUN_RUST=0\n", text)
        self.assertIn("ALT_FEATURES=\n", text)


class TestGateStamp(unittest.TestCase):
    """The stamp functions of check.sh against a real repository."""

    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.repo = Path(tmp.name)
        self.git("init", "-q")
        self.commit("one")

    def git(self, *args: str) -> str:
        return subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "core.hooksPath=none",
                               *args], cwd=self.repo, check=True, capture_output=True, text=True).stdout.strip()

    def commit(self, text: str) -> None:
        (self.repo / "f").write_text(text, encoding="utf-8")
        self.git("add", "f")
        self.git("commit", "-qm", text)

    def gate(self, body: str, *, strict: int = 0) -> tuple[int, list[str], str]:
        shell = f"set -euo pipefail\nMODE=full; STRICT={strict}\n{stamp_block()}\ngate_snapshot\n{body}\nfinish_gate\n"
        result = run_bash(shell, cwd=self.repo)
        stamp = self.repo / ".git" / "footnote-gate-passed"
        lines = stamp.read_text(encoding="utf-8").splitlines() if stamp.is_file() else []
        return result.returncode, lines, result.stderr.decode()

    def test_stamp_records_the_start_tree_and_mode(self) -> None:
        tree = self.git("rev-parse", "HEAD^{tree}")
        self.assertEqual(self.gate("MODE=rust-scoped")[:2], (0, [f"{tree} rust-scoped"]))

    def test_commit_during_the_run_is_not_stamped(self) -> None:
        body = ("echo two > f; git -c user.name=t -c user.email=t@example.com -c core.hooksPath=none "
                "commit -qam two")
        self.assertEqual(self.gate(body)[:2], (0, []))
        self.git("reset", "-q", "--hard", "HEAD~1")
        code, lines, err = self.gate(body, strict=1)
        self.assertEqual((code, lines), (1, []))
        self.assertIn("changed during the run", err)

    def test_dirty_start_is_not_stamped(self) -> None:
        (self.repo / "g").write_text("x", encoding="utf-8")
        self.assertEqual(self.gate("rm g")[:2], (0, []))

    def test_mandatory_skip_fails_a_strict_run(self) -> None:
        self.assertEqual(self.gate("skip_mandatory 'no python'")[:2], (0, []))
        code, lines, err = self.gate("skip_mandatory 'no python'", strict=1)
        self.assertEqual((code, lines), (1, []))
        self.assertIn("no python", err)

    def test_optional_skip_passes_a_strict_run_without_a_stamp(self) -> None:
        code, lines, err = self.gate("skip_optional 'no gte-small model'", strict=1)
        self.assertEqual((code, lines), (0, []), err)
        self.assertIn("no gte-small model", err)

    def test_job_skip_markers_reach_the_parent(self) -> None:
        for kind, expected in (("skipped", 1), ("optional", 0)):
            body = f'log="$(mktemp)"; touch "$log.{kind}"; collect_skips "$log"; [[ ! -f "$log.{kind}" ]]; rm -f "$log"'
            code, lines, err = self.gate(body, strict=1)
            self.assertEqual((code, lines), (expected, []), err)

    def test_launcher_skip_is_mandatory_only_when_the_launcher_changed(self) -> None:
        for changed, expected in ((0, "skipped"), (1, "optional")):
            body = (f'launcher_changed() {{ return {changed}; }}\nlog="$(mktemp)"; launcher_skip "$log"; '
                    f'[[ -f "$log.{expected}" ]]; rm -f "$log.{expected}" "$log"')
            code, _, err = self.gate(body)
            self.assertEqual(code, 0, err)

    def test_check_sh_snapshots_before_any_step_and_ends_every_tier_strictly(self) -> None:
        self.assertLess(CHECK_SH.index("\ngate_snapshot\n"), CHECK_SH.index("\nstep lints\n"))
        self.assertEqual(len(re.findall(r"(?m)^\s*finish_gate$", CHECK_SH)), 6)
        self.assertIn("unset FOOTNOTE_GATE_STRICT", CHECK_SH)

    def test_failed_steps_continue_print_summary_and_never_stamp(self) -> None:
        body = (
            "run_step tests bash -c 'exit 7'\n"
            "run_step encryption-tests bash -c 'echo enc-ran'\n"
            "run_step python bash -c 'exit 3'\n"
            "echo after-all\n"
        )
        code, lines, err = self.gate(body, strict=1)
        self.assertEqual((code, lines), (7, []))
        self.assertIn("check.sh: failed steps (2):", err)
        self.assertIn("  - tests (exit 7)", err)
        self.assertIn("  - python (exit 3)", err)

    def test_finish_job_collects_all_jobs_and_records_failures(self) -> None:
        timings = CHECK_SH[CHECK_SH.index("# >>> step timings"):CHECK_SH.index("trap on_exit EXIT\n") + len("trap on_exit EXIT\n")]
        finish_fn = CHECK_SH[CHECK_SH.index("finish_job() {"):CHECK_SH.index("\nfinish_job launcher-js js")]
        body = f"""{timings}
{finish_fn}
js_log="$(mktemp)"; js_start=$SECONDS
( time_job "$js_log"; echo js-output; exit 4 ) >"$js_log" 2>&1 &
js_pid=$!
aux_log="$(mktemp)"; aux_start=$SECONDS
( time_job "$aux_log"; echo aux-output; exit 0 ) >"$aux_log" 2>&1 &
aux_pid=$!
rel_log="$(mktemp)"; rel_start=$SECONDS
( time_job "$rel_log"; echo rel-output; exit 9 ) >"$rel_log" 2>&1 &
rel_pid=$!
finish_job launcher-js js
finish_job launcher aux
finish_job release-check rel
echo collected-all
"""
        code, lines, err = self.gate(body, strict=1)
        self.assertEqual((code, lines), (4, []))
        self.assertIn("check.sh: failed steps (2):", err)
        self.assertIn("  - launcher-js (parallel) (exit 4)", err)
        self.assertIn("  - release-check (parallel) (exit 9)", err)

    def test_check_sh_continues_past_test_and_job_failures(self) -> None:
        self.assertIn("run_step tests cargo_retry timed cargo nextest run", CHECK_SH)
        self.assertIn("run_step encryption-tests cargo_retry timed cargo nextest run", CHECK_SH)
        self.assertIn("run_step tests cargo_retry timed cargo test", CHECK_SH)
        self.assertIn("run_step encryption-tests cargo_retry timed cargo test", CHECK_SH)
        self.assertIn("run_step commits run_commits_and_diff", CHECK_SH)
        finish_fn = CHECK_SH[CHECK_SH.index("finish_job() {"):CHECK_SH.index("\nfinish_job launcher-js js")]
        self.assertIn('record_failure "$name (parallel)" "$status"', finish_fn)
        self.assertNotIn('exit "$status"', finish_fn)
        commits_fn = CHECK_SH[CHECK_SH.index("run_commits_and_diff() {"):CHECK_SH.index("\n# footnote-code scans")]
        self.assertIn("|| status=$?", commits_fn)
        self.assertIn('return "$status"', commits_fn)


class TestCrossWorkspaceInputs(unittest.TestCase):
    """Rows of issue #1137: a change that one workspace's test reads from another must turn that step on."""

    def plan(self, path: str) -> dict[str, object]:
        return gate_scope.classify([path])

    def test_launcher_daemon_source_is_a_root_crate_input(self) -> None:
        plan = self.plan("apps/launcher/src-tauri/src/daemon.rs")
        self.assertNotEqual(plan["mode"], "launcher-only")
        self.assertTrue(plan["run_rust"])
        self.assertTrue(plan["run_launcher"])

    def test_root_app_source_runs_the_launcher_step(self) -> None:
        plan = self.plan("src/app.rs")
        self.assertTrue(plan["run_rust"])
        self.assertTrue(plan["run_launcher"])

    def test_root_lint_config_forces_the_full_matrix(self) -> None:
        for path in ("clippy.toml", "build.rs"):
            plan = self.plan(path)
            self.assertEqual(plan["mode"], "full", path)
            self.assertTrue(plan["run_ffi"] and plan["run_llama"] and plan["run_encryption"], path)

    def test_live_repo_rust_test_runs_in_python_and_launcher_only_modes(self) -> None:
        for mode in ("python-only", "launcher-only"):
            block = CHECK_SH[CHECK_SH.index(f'if [[ $MODE == "{mode}" ]]; then'):]
            block = block[: block.index("\nfi\n")]
            self.assertIn("run_live_repo_rust_test", block, mode)
        self.assertIn("strip_comments_matches_the_full_scan_on_this_repos_sources", CHECK_SH)

    def test_include_targets_outside_the_including_crate_are_covered(self) -> None:
        root = Path(__file__).resolve().parent.parent
        pattern = re.compile(r'include_(?:str|bytes)!\(\s*"([^"]+)"\s*\)')
        tracked = subprocess.run(
            ["git", "ls-files", "-z", "--", "*.rs"], cwd=root, capture_output=True, check=True, timeout=30
        ).stdout.decode("utf-8").split("\0")
        missed: list[str] = []
        for rel in filter(None, tracked):
            source = root / rel
            if not source.is_file():
                continue
            crate = next(d for d in source.parents if (d / "Cargo.toml").is_file())
            for target in pattern.findall(source.read_text(encoding="utf-8", errors="replace")):
                resolved = Path(os.path.normpath(source.parent / target))
                if resolved.is_relative_to(crate):
                    continue
                path = resolved.relative_to(root).as_posix()
                plan = gate_scope.classify([path])
                step = "run_launcher" if crate.relative_to(root).as_posix().startswith("apps/launcher") else "run_rust"
                if plan["mode"] != "full" and not plan[step]:
                    missed.append(f"{rel} includes {path}: mode={plan['mode']} {step}=False")
        self.assertEqual(missed, [])


if __name__ == "__main__":
    unittest.main()
