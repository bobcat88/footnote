"""The version rule's arithmetic (docs/VERSIONING.md): `python scripts/test_next_version.py`."""
import importlib.util
import json
import tempfile
import unittest
from pathlib import Path
from unittest import mock

spec = importlib.util.spec_from_file_location("next_version", Path(__file__).with_name("next-version.py"))
nv = importlib.util.module_from_spec(spec)
spec.loader.exec_module(nv)


class Rule(unittest.TestCase):
    def test_commit_kinds(self):
        self.assertEqual(nv.kind("feat(launcher): glass rework", ""), "feature")
        self.assertEqual(nv.kind("fix(hook): windows paths", ""), "patch")
        self.assertEqual(nv.kind("docs: versioning", ""), "patch")
        self.assertEqual(nv.kind("feat(mcp)!: rename footnote_recall", ""), "breaking")
        self.assertEqual(nv.kind("refactor(store): new schema", "Body.\n\nBREAKING CHANGE: memory.db needs a migration"), "breaking")
        self.assertEqual(nv.kind("Merge pull request #1", ""), "patch")

    def test_bumps_before_one(self):
        self.assertEqual(nv.bump("v0.1.0-alpha.3", ["feature", "patch"]), "0.2.0")
        self.assertEqual(nv.bump("v0.2.0", ["patch"]), "0.2.1")
        self.assertEqual(nv.bump("v0.2.1", ["breaking"]), "0.3.0")
        self.assertIsNone(nv.bump("v0.2.1", []))

    def test_bumps_from_one(self):
        self.assertEqual(nv.bump("v1.4.2", ["breaking", "feature"]), "2.0.0")
        self.assertEqual(nv.bump("v1.4.2", ["feature"]), "1.5.0")
        self.assertEqual(nv.bump("v1.4.2", ["patch", "patch"]), "1.4.3")

    def test_manifests_agree(self):
        found = nv.manifests()
        self.assertTrue(found, "no manifest read")
        self.assertEqual(set(found.values()), {found["Cargo.toml"]}, found)

    def test_main_rejects_unknown_set_flag(self):
        self.assertEqual(nv.main(["--set", "0.11.0", "--unknown-flag"]), 2)

    @staticmethod
    def _write_fixture(root: Path, version: str = "1.2.3", *, lock_pkg_version: str | None = None,
                       drop_launcher_lock_crate: bool = False) -> dict[Path, str]:
        pkg_ver = version if lock_pkg_version is None else lock_pkg_version
        cargo_lock_entries = "\n".join(
            f'[[package]]\nname = "{name}"\nversion = "{version}"\n'
            for name in sorted(nv.LOCK_CRATES["Cargo.lock"])
        )
        launcher_lock_entries = (
            ""
            if drop_launcher_lock_crate
            else f'[[package]]\nname = "footnote-launcher"\nversion = "{version}"\n'
        )
        files = {
            root / "Cargo.toml": f'[workspace.package]\nversion = "{version}"\n',
            root / "apps/launcher/src-tauri/Cargo.toml": f'[package]\nname = "footnote-launcher"\nversion = "{version}"\n',
            root / "apps/launcher/src-tauri/tauri.conf.json": json.dumps({"version": version}, indent=2) + "\n",
            root / "apps/launcher/package.json": json.dumps({"name": "footnote-launcher", "version": version}, indent=2) + "\n",
            root / "apps/launcher/package-lock.json": json.dumps(
                {
                    "name": "footnote-launcher",
                    "version": version,
                    "lockfileVersion": 3,
                    "packages": {
                        "": {
                            "name": "footnote-launcher",
                            "version": pkg_ver,
                        }
                    },
                },
                indent=2,
            ) + "\n",
            root / "Cargo.lock": cargo_lock_entries,
            root / "apps/launcher/src-tauri/Cargo.lock": launcher_lock_entries,
        }
        for path, text in files.items():
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text, encoding="utf-8", newline="")
        return files

    def test_check_catches_stale_package_lock_root_package_version(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self._write_fixture(root, version="1.2.3", lock_pkg_version="1.2.2")
            with mock.patch.object(nv, "ROOT", root):
                found = nv.manifests()
                self.assertEqual(found["apps/launcher/package-lock.json"], "1.2.3")
                self.assertEqual(found['apps/launcher/package-lock.json (packages[""])'], "1.2.2")
                self.assertEqual(nv.main(["--check"]), 1)

    def test_set_version_aborts_before_writing_any_file_on_bad_count(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            originals = self._write_fixture(root, version="1.2.3", drop_launcher_lock_crate=True)
            with mock.patch.object(nv, "ROOT", root):
                with self.assertRaises(SystemExit) as ctx:
                    nv.set_version("1.2.4")
            self.assertIn("no files modified", str(ctx.exception))
            for path, original in originals.items():
                self.assertEqual(path.read_text(encoding="utf-8"), original, f"{path} was modified")

    def test_set_version_updates_all_manifests_including_package_lock_root(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self._write_fixture(root, version="1.2.3")
            with mock.patch.object(nv, "ROOT", root):
                nv.set_version("1.2.4")
                self.assertEqual(nv.main(["--check"]), 0)
                lock = json.loads((root / "apps/launcher/package-lock.json").read_text(encoding="utf-8"))
                self.assertEqual(lock["version"], "1.2.4")
                self.assertEqual(lock["packages"][""]["version"], "1.2.4")


if __name__ == "__main__":
    unittest.main()
