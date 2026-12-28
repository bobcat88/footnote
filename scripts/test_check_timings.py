"""Unit tests for the step timings of scripts/check.sh."""

from __future__ import annotations

import re
import subprocess
import sys
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import release_local  # noqa: E402

SCRIPT = (Path(__file__).parent / "check.sh").read_text(encoding="utf-8")
# The helpers, the cleanup functions and the EXIT trap.
PRELUDE = SCRIPT[SCRIPT.index("# >>> step timings"):SCRIPT.index("trap on_exit EXIT\n") + len("trap on_exit EXIT\n")]


def run(body: str) -> tuple[int, dict[str, int], str]:
    """Run `body` under the check.sh prelude; return the exit status, the summary rows and the header."""
    shell = "set -euo pipefail\n" + PRELUDE + body
    result = subprocess.run([release_local.find_git_bash(), "-s"], input=shell.encode(), capture_output=True, check=False, timeout=60)
    out = result.stdout.decode().replace("\r", "")
    header = next((line for line in out.splitlines() if line.startswith("check.sh: step timings")), "")
    rows = {m[1]: int(m[2]) for m in re.finditer(r"^  (\S.*?) +(\d+)$", out, flags=re.M)}
    return result.returncode, rows, header


class StepTimings(unittest.TestCase):
    def test_summary_lists_each_phase_once_and_adds_repeats(self) -> None:
        code, rows, header = run(
            "step fmt\nSECONDS=$((SECONDS + 3))\n"
            "step clippy\nSECONDS=$((SECONDS + 40))\n"
            "step fmt\nSECONDS=$((SECONDS + 2))\n"
        )
        self.assertEqual(code, 0)
        self.assertEqual(list(rows), ["fmt", "clippy"])
        self.assertGreaterEqual(rows["fmt"], 5)
        self.assertGreaterEqual(rows["clippy"], 40)
        self.assertIn("(exit 0, total ", header)

    def test_failure_keeps_the_status_and_marks_the_phase(self) -> None:
        code, rows, header = run("step lints\nstep tests\n(exit 7)\nstep never\n")
        self.assertEqual(code, 7)
        self.assertEqual(list(rows), ["lints", "tests (failed)"])
        self.assertIn("(exit 7, ", header)

    def test_recorded_failed_step_marks_actual_failure_not_current_step(self) -> None:
        code, rows, header = run(
            "step lints\n"
            "step tests\n"
            "FAILED_STEPS=(tests)\n"
            "step commits\n"
            "exit 1\n"
        )
        self.assertEqual(code, 1)
        self.assertEqual(list(rows), ["lints", "tests (failed)", "commits"])
        self.assertIn("(exit 1, ", header)

    def test_finish_job_failure_marks_parallel_label_only(self) -> None:
        helpers = (
            SCRIPT[SCRIPT.index("record_failure() {"):SCRIPT.index("run_step() {")]
            + SCRIPT[SCRIPT.index("collect_skips() {"):SCRIPT.index("# A Launcher step that cannot run here")]
            + SCRIPT[SCRIPT.index("finish_job() {"):SCRIPT.index("finish_job launcher-js js")]
        )
        code, rows, header = run(
            helpers
            + "FAILED_CODES=()\n"
            "step launcher\n"
            "step_end\n"
            'aux_log="$(mktemp)"; aux_start=$SECONDS\n'
            '( exit 4 ) >"$aux_log" 2>&1 & aux_pid=$!\n'
            "finish_job launcher aux\n"
            "exit 4\n"
        )
        self.assertEqual(code, 4)
        self.assertEqual(list(rows), ["launcher", "launcher (parallel) (failed)"])
        self.assertIn("(exit 4, ", header)

    def test_parallel_job_reports_its_own_time(self) -> None:
        code, rows, _ = run(
            'rel_log="$(mktemp)"; rel_start=$SECONDS\n'
            '( time_job "$rel_log"; SECONDS=$((SECONDS + 25)); exit 3 ) & rel_pid=$!\n'
            'status=0; wait "$rel_pid" || status=$?; rel_pid=""\n'
            'add_job release-check "$rel_log" "$rel_start"\n'
            '[[ $status -eq 3 && ! -f "$rel_log.secs" ]]\n'
        )
        self.assertEqual(code, 0)
        self.assertGreaterEqual(rows["release-check (parallel)"], 25)

    def test_job_stopped_by_a_failure_is_still_listed(self) -> None:
        code, rows, _ = run(
            'aux_log="$(mktemp)"; aux_start=$SECONDS\n'
            '( sleep 30 ) >/dev/null 2>&1 & aux_pid=$!\n'
            "step tests\nfalse\n"
        )
        self.assertEqual(code, 1)
        self.assertEqual(list(rows), ["launcher stopped (parallel)", "tests (failed)"])

    def test_every_required_phase_is_instrumented(self) -> None:
        for name in ("lints", "fmt", "clippy", "tests", "encryption-tests", "launcher", "python", "commits"):
            self.assertRegex(SCRIPT, rf"(?m)^\s*step {name}$")
        for name, prefix in (("launcher", "aux"), ("launcher-js", "js"), ("release-check", "rel"), ("python", "py")):
            self.assertRegex(SCRIPT, rf"(?m)^finish_job {name} {prefix}$")

    def test_stopped_jobs_and_their_markers_are_cleaned(self) -> None:
        code, rows, _ = run(
            'js_log="$(mktemp)"; js_start=$SECONDS; py_log="$(mktemp)"; py_start=$SECONDS\n'
            'touch "$py_log.skipped" "$js_log.optional"\n'
            '( sleep 30 ) >/dev/null 2>&1 & js_pid=$!\n'
            '( sleep 30 ) >/dev/null 2>&1 & py_pid=$!\n'
            'trap \'s=$?; on_exit || true; [[ ! -e $py_log && ! -e $py_log.skipped && ! -e $js_log.optional ]] || exit 9; exit $s\' EXIT\n'
            "false\n"
        )
        self.assertEqual(code, 1)
        self.assertEqual(list(rows), ["launcher-js stopped (parallel)", "python stopped (parallel)"])


class ParallelJobs(unittest.TestCase):
    def job(self, name: str) -> str:
        """The body of the background subshell whose log variable is `<name>_log`."""
        start = SCRIPT.index(f'time_job "${name}_log"')
        return SCRIPT[start:SCRIPT.index(f') >"${name}_log" 2>&1 &', start)]

    def test_launcher_js_and_rust_are_separate_jobs(self) -> None:
        js, rust = self.job("js"), self.job("aux")
        self.assertIn("run_launcher_js_checks", js)
        self.assertNotIn("cargo", js)
        self.assertNotIn("run_launcher_js_checks", rust)
        self.assertLess(rust.index("mkdir -p apps/launcher/dist"), rust.index("cargo clippy"))
        self.assertLess(rust.index("cargo clippy"), rust.index("cargo test"))

    def test_launcher_dist_created_before_clippy_in_fast_and_launcher_only(self) -> None:
        fast_start = SCRIPT.index('if [[ $MODE == "fast" ]]; then')
        fast_end = SCRIPT.index('if [[ $MODE == "launcher-only" ]]; then', fast_start)
        fast = SCRIPT[fast_start:fast_end]
        self.assertLess(fast.index("mkdir -p apps/launcher/dist"), fast.index("cargo clippy --locked --manifest-path apps/launcher/src-tauri/Cargo.toml"))

        launcher_end = SCRIPT.index("# full and rust-scoped modes", fast_end)
        launcher = SCRIPT[fast_end:launcher_end]
        self.assertLess(launcher.index("mkdir -p apps/launcher/dist"), launcher.index("cargo clippy --locked --manifest-path apps/launcher/src-tauri/Cargo.toml"))

    def test_python_and_release_check_start_after_the_tests(self) -> None:
        tests_end = SCRIPT.index("\nstep_end\n")
        for name in ("rel", "py"):
            self.assertGreater(SCRIPT.index(f'time_job "${name}_log"'), tests_end)
        self.assertIn("run_python_checks", self.job("py"))
        self.assertIn('"$py_log.skipped"', self.job("py"))
        # Both start before either is waited for.
        self.assertLess(SCRIPT.index("py_pid=$!"), SCRIPT.index("\nfinish_job launcher-js js"))


class GgufDllPath(unittest.TestCase):
    HELPERS = SCRIPT[SCRIPT.index("posix_path() {"):SCRIPT.index("# Runs in side_cargo's subshell")]

    def _run_helper(self, body: str) -> str:
        bash = release_local.find_git_bash()
        shell = "set -euo pipefail\n" + self.HELPERS + body
        result = subprocess.run([bash, "-s"], input=shell.encode(), capture_output=True, check=False, timeout=30)
        self.assertEqual(result.returncode, 0, result.stderr.decode(errors="replace"))
        return result.stdout.decode().replace("\r", "").strip()

    def test_run_helper_uses_find_git_bash(self) -> None:
        fake_bash = str(Path("custom-git") / "bin" / "bash.exe")
        fake_ok = subprocess.CompletedProcess(args=[fake_bash, "-s"], returncode=0, stdout=b"ok\n", stderr=b"")
        with mock.patch.object(release_local, "find_git_bash", return_value=fake_bash), \
                mock.patch.object(subprocess, "run", return_value=fake_ok) as mocked_run:
            self.assertEqual(self._run_helper("echo ok\n"), "ok")
        self.assertEqual(mocked_run.call_args.args[0], [fake_bash, "-s"])

    def test_posix_path_converts_windows_drive_paths(self) -> None:
        out = self._run_helper(
            r'''
posix_path 'D:/Projets/Footnote/crates/gguf-runtime/target/debug/build/llama-cpp-sys-2/abc/out/bin'
posix_path 'D:\Projets\Footnote\crates\gguf-runtime\target\debug\build\llama-cpp-sys-2\abc\out\bin'
posix_path '/usr/local/lib'
'''
        )
        self.assertEqual(
            out.splitlines(),
            [
                "/d/Projets/Footnote/crates/gguf-runtime/target/debug/build/llama-cpp-sys-2/abc/out/bin",
                "/d/Projets/Footnote/crates/gguf-runtime/target/debug/build/llama-cpp-sys-2/abc/out/bin",
                "/usr/local/lib",
            ],
        )

    def test_gguf_dll_dir_prefers_installed_out_bin_and_newest_hash(self) -> None:
        import os
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            old_bin = root / "debug" / "build" / "llama-cpp-sys-2" / "oldhash" / "out" / "bin"
            new_bin = root / "debug" / "build" / "llama-cpp-sys-2" / "newhash" / "out" / "bin"
            inter = root / "debug" / "build" / "llama-cpp-sys-2" / "newhash" / "out" / "build" / "bin" / "Release"
            for d in (old_bin, new_bin, inter):
                d.mkdir(parents=True, exist_ok=True)
            for p, ts in ((old_bin / "llama.dll", 1000), (new_bin / "llama.dll", 2000), (inter / "llama.dll", 3000)):
                p.write_bytes(b"dll")
                os.utime(p, (ts, ts))
            posix_root = str(root).replace("\\", "/")
            got = self._run_helper(f'gguf_dll_dir "$(posix_path {posix_root!r})"\n')
            self.assertTrue(got.endswith("/newhash/out/bin"), got)
            self.assertNotIn(":", got)


if __name__ == "__main__":
    unittest.main()
