"""Tests for the plugin release files (#388): plugins_manifest.py, the release key the pipeline checks signatures with being the
key the engine pins, and the optional GGUF runtime's release assets (#458)."""

from __future__ import annotations

import hashlib
import json
import os
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import plugins_manifest  # noqa: E402
import release_local  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent


class ReleaseKeyTest(unittest.TestCase):
    def test_ci_release_key_is_the_first_pinned_key(self) -> None:
        ci = (ROOT / ".gitlab-ci.yml").read_text(encoding="utf-8")
        signing = (ROOT / "src" / "signing.rs").read_text(encoding="utf-8")
        ci_keys = set(re.findall(r"RELEASE_PUBLIC_KEY:\s*([0-9a-f]{64})\b", ci))
        pinned = re.search(r"PINNED_RELEASE_KEYS:[^=]*=\s*&\[\s*\"([0-9a-f]{64})\"", signing)
        self.assertTrue(ci_keys, "no RELEASE_PUBLIC_KEY in .gitlab-ci.yml")
        self.assertIsNotNone(pinned, "no PINNED_RELEASE_KEYS in src/signing.rs")
        self.assertEqual(ci_keys, {pinned.group(1)})


PIN_VAR = "FOOTNOTE_PLUGIN_PINNED_SHA256_GPU_VULKAN"


def ci_job(name: str) -> str:
    """The text of CI job `name`, up to the next top-level key."""
    ci = (ROOT / ".gitlab-ci.yml").read_text(encoding="utf-8")
    match = re.search(rf"^{re.escape(name)}:\n(.*?)(?=^\S|\Z)", ci, re.M | re.S)
    if match is None:
        raise AssertionError(f"no {name} job in .gitlab-ci.yml")
    return match.group(1)


def installer_windows_script() -> str:
    """The text of the installer:windows job, up to the next top-level key."""
    return ci_job("installer:windows")


class PinnedGpuHashTest(unittest.TestCase):
    """The Windows release engine pins the SHA-256 of the ggml-vulkan.dll built beside it (#388)."""

    def setUp(self) -> None:
        self.job = installer_windows_script()

    def index(self, needle: str, start: int = 0) -> int:
        i = self.job.find(needle, start)
        self.assertNotEqual(i, -1, f"{needle!r} not found in installer:windows")
        return i

    def test_the_engine_reads_the_variable_ci_sets(self) -> None:
        for path in (ROOT / "src" / "plugins" / "spec.rs", ROOT / "crates" / "search" / "src" / "device.rs"):
            self.assertIn(f'option_env!("{PIN_VAR}")', path.read_text(encoding="utf-8"), path)

    def test_the_hash_is_pinned_then_the_engine_rebuilt(self) -> None:
        # The GGUF runtime builds the Vulkan module (#458); the engine is built once, after the pin, with no llama.cpp.
        runtime = self.index("cargo build --release --locked --manifest-path crates/gguf-runtime/Cargo.toml --features vulkan")
        generator = self.index("Remove-Item Env:\\CMAKE_GENERATOR", runtime)
        sha = self.index("$gsha = (Get-FileHash $gpuModule -Algorithm SHA256).Hash.ToLower()", generator)
        check = self.index("$gsha -notmatch '^[0-9a-f]{64}$'", sha)
        pin = self.index(f"$env:{PIN_VAR} = $gsha", check)
        build = self.index("cargo build --release --locked --features gpu-module", pin)
        exit_check = self.index("if ($LASTEXITCODE) { exit $LASTEXITCODE }", build)
        self.index(f"Remove-Item Env:\\{PIN_VAR}", exit_check)
        self.assertLess(self.index("$gpuModule = (Resolve-Path gpu\\ggml-vulkan.dll).Path"), sha)
        self.assertLess(self.index('"$gsha  ggml-vulkan.dll" | Set-Content'), pin)
        self.assertNotIn("--features vulkan\n", self.job[pin:])

    def test_the_engine_has_no_startup_import_of_llama_cpp(self) -> None:
        build = self.index("cargo build --release --locked --features gpu-module")
        dump = self.index("llvm-objdump.exe\" -p $engine", build)
        self.index("if ($imports -match '(?i)llama|ggml') { throw", dump)
        # And a clean probe (engine and VC++ runtime only) starts and reports its status.
        self.index("Copy-Item $engine, \"$runtime\\*.dll\" probe\\")
        self.index("& probe\\footnote.exe status")
        self.assertNotIn("ModulesDir", self.job)

    def test_the_built_engine_says_it_carries_the_pin(self) -> None:
        unset = self.index(f"Remove-Item Env:\\{PIN_VAR}")
        offer = self.index("& $engine plugins install gpu-vulkan 2>&1", unset)
        self.assertNotIn("--yes", self.job[offer : self.job.index("\n", offer)])
        self.index("$offer -notmatch 'SHA-256 pinned in this engine'", offer)

    def test_the_probe_installs_the_module_as_the_engine_expects(self) -> None:
        copy = self.index('Copy-Item $gpuModule, "$gpuModule.sha256" probe\\state\\gpu\\')
        receipt = self.index("probe\\state\\plugins\\gpu-vulkan\\installed.json", copy)
        runtime = self.index("\"$rtDir\\installed.json\"", receipt)
        verify = self.index("& probe\\footnote.exe plugins verify 2>&1", runtime)
        listing = self.index("& probe\\footnote.exe models list", verify)
        self.index("'\"ready\":\\s*true'", listing)
        self.index("ggml_backend_init", verify)

    def test_the_probe_receipt_has_every_receipt_field(self) -> None:
        plugins = (ROOT / "src" / "plugins" / "receipt.rs").read_text(encoding="utf-8")
        body = re.search(r"pub struct Receipt \{(.*?)\n\}", plugins, re.S)
        self.assertIsNotNone(body, "no Receipt in src/plugins/receipt.rs")
        fields = set(re.findall(r"pub (\w+):", body.group(1)))
        start = self.index("[ordered]@{")
        block = self.job[start : self.index("ConvertTo-Json", start)]
        self.assertEqual(set(re.findall(r"(\w+) = ", block)), fields)
        for value in ("id = 'gpu-vulkan'", "name = 'Vulkan GPU acceleration'", "platform = 'windows-x64'",
                      "version = $engineVersion", "abi_version = 1", "sha256 = $gsha", "signature_key_id = $null"):
            self.assertIn(value, block)
        # The GGUF runtime's receipt (#458), with its files.
        start = self.index("id = 'gguf-runtime'")
        block = self.job[start : self.index("ConvertTo-Json", start)]
        self.assertEqual(set(re.findall(r"(\w+) = ", block)), fields)
        self.assertIn("files = $companions", block)
        self.assertIn("abi_version = 3", block)

    def test_ci_yaml_parses(self) -> None:
        try:
            import yaml
        except ImportError:
            self.skipTest("PyYAML is not installed")
        jobs = yaml.safe_load((ROOT / ".gitlab-ci.yml").read_text(encoding="utf-8"))
        self.assertIn("installer:windows", jobs)
        self.assertIn("check:windows", jobs)

    def test_windows_compile_check_mr_job(self) -> None:
        job = ci_job("check:windows")
        self.assertIn("extends: .windows", job)
        self.assertIn("cargo check --locked --workspace --all-targets", job)
        self.assertIn("when: manual", job)
        self.assertIn("allow_failure: true", job)
        for path in ("- src/**/*", "- crates/**/*", "- Cargo.toml"):
            self.assertIn(path, job)


class GgufRuntimeReleaseTest(unittest.TestCase):
    """The optional GGUF runtime (#458) is built for Windows and Linux, and every file is signed, listed and published."""

    def test_windows_runtime_files_are_job_artifacts(self) -> None:
        job = installer_windows_script()
        self.assertIn('Copy-Item "$env:CARGO_TARGET_DIR\\release\\footnote_gguf.dll" gguf\\', job)
        self.assertIn("foreach ($f in 'llama.dll', 'ggml.dll', 'ggml-base.dll')", job)
        self.assertIn('Copy-Item "$($backends.FullName)\\ggml-cpu-*.dll" gguf\\', job)
        self.assertNotIn("llama-common", job.replace("does not import llama-common.dll", ""))
        self.assertRegex(job, r"(?m)^      - gguf/$")

    def test_linux_runtime_job_builds_the_runtime_crate(self) -> None:
        job = ci_job("gguf-runtime:linux")
        self.assertIn("mkdir -p target/release/build/deps", job)
        self.assertIn("cargo build --release --locked --manifest-path crates/gguf-runtime/Cargo.toml", job)
        self.assertIn('cp -L "$out"/backends/libggml-cpu-*.so gguf-linux/', job)
        self.assertIn("- gguf-linux/", job)

    def test_check_sh_gguf_checks_creates_debug_build_deps(self) -> None:
        check_sh = (ROOT / "scripts" / "check.sh").read_text(encoding="utf-8")
        match = re.search(r"^gguf_checks\(\) \{\n.*?\n\}", check_sh, re.M | re.S)
        self.assertIsNotNone(match, "no gguf_checks() in scripts/check.sh")
        fn = match.group(0)
        resolve = fn.find('target="${CARGO_TARGET_DIR:-crates/gguf-runtime/target}"')
        mkdir = fn.find('mkdir -p "$target/debug/build/deps"')
        clippy = fn.find("cargo clippy --locked --manifest-path crates/gguf-runtime/Cargo.toml")
        self.assertNotEqual(resolve, -1, "gguf_checks must resolve target dir")
        self.assertNotEqual(mkdir, -1, "gguf_checks must create $target/debug/build/deps")
        self.assertNotEqual(clippy, -1, "gguf_checks must run cargo clippy on crates/gguf-runtime")
        self.assertLess(resolve, mkdir, "target dir must be resolved before mkdir -p")
        self.assertLess(mkdir, clippy, "debug/build/deps must be created before cargo clippy")

        with tempfile.TemporaryDirectory() as tmp:
            target = Path(tmp) / "target"
            build_dir = target / "debug" / "build"
            build_dir.mkdir(parents=True)
            real_lib = build_dir / "libllama.so.0"
            real_lib.write_bytes(b"ok")
            subdir = build_dir / "llama-cpp-sys-2-deadbeef"
            subdir.mkdir()
            symlinks_created = False
            try:
                os.symlink(build_dir / "missing.so", build_dir / "libggml-base.so")
                os.symlink(build_dir / "missing.so", build_dir / "libllama.so")
                os.symlink(real_lib, build_dir / "libllama.so.valid")
                os.symlink(subdir / "missing.so", subdir / "libggml-sub.so")
                symlinks_created = True
            except OSError:
                pass
            harness = (
                "set -euo pipefail\n"
                'WINDOWS_CMAKE="/nonexistent/cmake"\n'
                'gguf_dll_dir() { :; }\n'
                'timed() { "$@"; }\n'
                'cargo_retry() {\n'
                '  test -d "$CARGO_TARGET_DIR/debug/build/deps" || { echo "MISSING_DEPS:$*"; exit 9; }\n'
                '  echo "CALL:$*"\n'
                '}\n'
                + fn
                + "\ngguf_checks\n"
            )
            env = dict(os.environ, CARGO_TARGET_DIR=str(target))
            result = subprocess.run(
                [release_local.find_git_bash(), "-s"],
                input=harness.encode("utf-8"),
                env=env,
                capture_output=True,
                check=False,
                timeout=30,
            )
            out = result.stdout.decode("utf-8", errors="replace")
            self.assertEqual(result.returncode, 0, f"stdout={out}\nstderr={result.stderr.decode('utf-8', errors='replace')}")
            self.assertTrue((target / "debug" / "build" / "deps").is_dir())
            self.assertIn("CALL:cargo clippy --locked --manifest-path crates/gguf-runtime/Cargo.toml", out)
            if symlinks_created:
                self.assertFalse(os.path.lexists(build_dir / "libggml-base.so"))
                self.assertFalse(os.path.lexists(build_dir / "libllama.so"))
                self.assertTrue(os.path.lexists(build_dir / "libllama.so.valid"))
                self.assertTrue(os.path.lexists(subdir / "libggml-sub.so"))

    def test_every_runtime_file_is_signed_listed_and_published(self) -> None:
        sign = ci_job("sign:release")
        self.assertIn("gguf-runtime:linux", sign.split("needs:")[1].splitlines()[0])
        self.assertIn('for f in gguf/*.dll gguf-linux/*.so; do set -- "$@" --file "$f"; done', sign)
        self.assertIn('--plugin "gguf-runtime:windows-x64:$f"', sign)
        self.assertIn('--plugin "gguf-runtime:linux-x64:$f"', sign)
        for path in ("gguf/*.sig", "gguf-linux/*.sig"):
            self.assertIn(f"- {path}", sign)
        publish = ci_job("publish")
        self.assertIn("gguf-runtime:linux", publish)
        self.assertIn("gguf/*.dll gguf/*.dll.sha256 gguf/*.dll.sig", publish)
        self.assertIn("gguf-linux/*.so gguf-linux/*.so.sha256 gguf-linux/*.so.sig", publish)

    def test_the_engine_reads_the_files_the_release_names(self) -> None:
        llama = (ROOT / "crates" / "search" / "src" / "llama.rs").read_text(encoding="utf-8")
        abi = (ROOT / "crates" / "gguf-runtime" / "src" / "abi.rs").read_text(encoding="utf-8")
        self.assertIn('pub const RUNTIME_PLUGIN_ID: &str = "gguf-runtime";', llama)
        self.assertIn('"{}footnote_gguf{}"', abi)
        self.assertIn('["ggml-base", "ggml", "llama"]', abi)

    def test_the_installer_ships_no_llama_cpp(self) -> None:
        iss = (ROOT / "installer" / "footnote.iss").read_text(encoding="utf-8")
        self.assertNotIn("ModulesDir", iss)
        self.assertNotIn("ggml-cpu-*.dll\"; DestDir", iss)


class ManifestTest(unittest.TestCase):
    def test_entries_come_from_the_built_file(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            dll = Path(tmp) / "ggml-vulkan.dll"
            dll.write_bytes(b"built module")
            out = Path(tmp) / "plugins-manifest.json"
            code = plugins_manifest.main(
                ["--version", "v0.18.0", "--out", str(out), "--plugin", f"gpu-vulkan:windows-x64:{dll}"]
            )
            self.assertEqual(code, 0)
            data = json.loads(out.read_text(encoding="utf-8"))
        self.assertEqual(data["version"], "0.18.0")
        self.assertEqual(
            data["plugins"],
            [
                {
                    "id": "gpu-vulkan",
                    "platform": "windows-x64",
                    "asset": "ggml-vulkan.dll",
                    "version": "0.18.0",
                    "abi_version": 1,
                    "size": len(b"built module"),
                    "sha256": hashlib.sha256(b"built module").hexdigest(),
                }
            ],
        )

    def test_a_plugin_with_several_files_has_one_entry_per_file(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            names = ["footnote_gguf.dll", "llama.dll", "ggml-cpu-haswell.dll"]
            for n in names:
                (Path(tmp) / n).write_bytes(n.encode())
            data = plugins_manifest.manifest(
                "0.18.0", [f"gguf-runtime:windows-x64:{Path(tmp) / n}" for n in names]
            )
        self.assertEqual([e["asset"] for e in data["plugins"]], names)
        self.assertEqual({e["id"] for e in data["plugins"]}, {"gguf-runtime"})
        self.assertEqual({e["abi_version"] for e in data["plugins"]}, {3})

    def test_bad_entries_are_refused(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            ok = Path(tmp) / "a.dll"
            ok.write_bytes(b"x")
            for spec in ["gpu-vulkan", f"GPU:windows-x64:{ok}", f"x:win/x64:{ok}", f"x:windows-x64:{tmp}/missing.dll"]:
                with self.assertRaises(ValueError, msg=spec):
                    plugins_manifest.manifest("1.0.0", [spec])
            with self.assertRaises(ValueError):
                plugins_manifest.manifest("1.0 0", [f"x:windows-x64:{ok}"])


class LangCppReleaseTest(unittest.TestCase):
    """The optional C++ grammar plugin (#386, #701) is built, signed, manifested, published, and deps-reported."""

    def test_windows_lang_cpp_is_built_and_exported(self) -> None:
        job = installer_windows_script()
        self.assertIn("cargo build --release --locked --manifest-path crates/lang-cpp/Cargo.toml", job)
        self.assertIn("footnote-lang-cpp-x86_64-pc-windows-msvc.dll", job)
        self.assertRegex(job, r"(?m)^      - lang-cpp/$")

    def test_linux_lang_cpp_job_builds_the_plugin(self) -> None:
        job = ci_job("lang-cpp:linux")
        self.assertIn("cargo build --release --locked --manifest-path crates/lang-cpp/Cargo.toml", job)
        self.assertIn("footnote-lang-cpp-x86_64-unknown-linux-gnu.so", job)
        self.assertIn("- lang-cpp-linux/", job)

    def test_lang_cpp_is_signed_listed_published_and_deps_reported(self) -> None:
        sign = ci_job("sign:release")
        self.assertIn("lang-cpp:linux", sign.split("needs:")[1].splitlines()[0])
        self.assertIn("lang-cpp/*.dll", sign)
        self.assertIn("lang-cpp-linux/*.so", sign)
        self.assertIn('--plugin "lang-cpp:windows-x64:$f"', sign)
        self.assertIn('--plugin "lang-cpp:linux-x64:$f"', sign)
        for path in ("lang-cpp/*.sig", "lang-cpp-linux/*.sig"):
            self.assertIn(f"- {path}", sign)

        publish = ci_job("publish")
        self.assertIn("lang-cpp:linux", publish.split("needs:")[1].splitlines()[0])
        self.assertIn("lang-cpp/*.dll", publish)
        self.assertIn("lang-cpp-linux/*.so", publish)

        deps = ci_job("deps:report")
        self.assertIn("crates/lang-cpp/Cargo.toml", deps)

    def test_rust_lang_cpp_asset_covers_x86_64_and_aarch64(self) -> None:
        for rel in ("crates/code/src/ts/cpp_plugin.rs", "src/plugins/spec.rs"):
            text = (ROOT / rel).read_text(encoding="utf-8")
            for asset in (
                "footnote-lang-cpp-x86_64-pc-windows-msvc.dll",
                "footnote-lang-cpp-aarch64-pc-windows-msvc.dll",
                "footnote-lang-cpp-aarch64-apple-darwin.dylib",
                "footnote-lang-cpp-x86_64-apple-darwin.dylib",
                "footnote-lang-cpp-x86_64-unknown-linux-gnu.so",
                "footnote-lang-cpp-aarch64-unknown-linux-gnu.so",
            ):
                self.assertIn(asset, text, f"{asset} missing from {rel}")


if __name__ == "__main__":
    unittest.main()
