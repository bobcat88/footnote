#!/usr/bin/env python3
"""Tests for scripts/connectors_catalog.py (#73). Run: python scripts/test_connectors_catalog.py"""

from __future__ import annotations

import copy
import io
import json
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import connectors_catalog as cat  # noqa: E402

PAGE = """# Sample

## Purpose
Reads files.
## Provenance
Version 1.2.3.
## Compatibility
Node.
## Permissions
Read only.
## Enable
`client add sample -- npx -y @scope/sample@1.2.3 --read-only <folder>`
## Verify
`client list`
## Remove
`client remove sample`
## Verification record
NOT RUN
"""

ENTRY = {
    "id": "sample-read-only",
    "name": "Sample",
    "purpose": "Reads files.",
    "doc": "sample.md",
    "reviewed": "2026-11-25",
    "source": {
        "repository": "https://example.org/sample",
        "registry": "npm",
        "package": "@scope/sample",
        "version": "1.2.3",
        "integrity": "sha512-AAAA+/bb==",
        "license": "MIT",
    },
    "permissions": {"files": "read one folder", "writes": "none", "network": "none", "credentials": "none"},
    "tools": ["read_text_file"],
    "clients": {
        "client": {
            "enable": ["client add sample -- npx -y @scope/sample@1.2.3 --read-only <folder>"],
            "verify": ["client list"],
            "remove": ["client remove sample"],
        }
    },
    "verified": {"status": "passed", "date": "2026-11-25", "clients": {"client": "1.0.0"}},
}


class TestConnectorsCatalog(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def write(self, entries: list[dict], page: str = PAGE, schema: int = 1) -> tuple[list[str], list[str]]:
        (self.dir / "catalog.json").write_text(json.dumps({"schema": schema, "connectors": entries}), encoding="utf-8")
        (self.dir / "sample.md").write_text(page, encoding="utf-8")
        return cat.check_catalog(self.dir)

    def entry(self, **changes: object) -> dict:
        e = copy.deepcopy(ENTRY)
        for path, value in changes.items():
            node = e
            *parents, last = path.split("__")
            for p in parents:
                node = node[p]
            if value is None:
                node.pop(last, None)
            else:
                node[last] = value
        return e

    def assert_error(self, result: tuple[list[str], list[str]], fragment: str) -> None:
        errors, _ = result
        self.assertTrue(any(fragment in e for e in errors), f"no error with {fragment!r} in {errors}")

    def test_a_complete_entry_passes(self) -> None:
        self.assertEqual(self.write([self.entry()]), ([], []))

    def test_the_shipped_catalog_has_no_errors(self) -> None:
        errors, _ = cat.check_catalog()
        self.assertEqual(errors, [])

    def test_a_version_range_or_tag_is_refused(self) -> None:
        for version in ("^1.2.3", "~1.2", "1.x", ">=1.2.3", "*", "latest", "1.2"):
            with self.subTest(version=version):
                self.assert_error(self.write([self.entry(source__version=version)]), "not an exact version")
        sha = "0123456789abcdef0123456789abcdef01234567"
        e = self.entry(source__version=sha)
        e["clients"]["client"]["enable"] = [f"client add sample -- npx -y @scope/sample@{sha}"]
        self.assertEqual(self.write([e], page=PAGE.replace("1.2.3", sha))[0], [])

    def test_a_command_that_runs_the_package_unpinned_is_refused(self) -> None:
        e = self.entry()
        e["clients"]["client"]["enable"] = ["client add sample -- npx -y @scope/sample --read-only <folder>"]
        self.assert_error(self.write([e]), "without @1.2.3")

    def test_every_client_needs_enable_verify_and_remove(self) -> None:
        for action in cat.ACTIONS:
            with self.subTest(action=action):
                e = self.entry()
                del e["clients"]["client"][action]
                self.assert_error(self.write([e]), f"no {action} command")

    def test_provenance_and_permissions_are_required(self) -> None:
        self.assert_error(self.write([self.entry(source__license=None)]), "source.license")
        self.assert_error(self.write([self.entry(source__integrity="md5-xyz")]), "source.integrity")
        self.assert_error(self.write([self.entry(source__repository="http://example.org")]), "https URL")
        self.assert_error(self.write([self.entry(permissions__network=None)]), "permissions.network")
        self.assert_error(self.write([self.entry(tools=[])]), "tools must list")

    def test_the_entry_page_needs_its_sections_and_version(self) -> None:
        self.assert_error(self.write([self.entry()], page=PAGE.replace("## Remove", "## Uninstall")), "'## Remove'")
        self.assert_error(self.write([self.entry()], page=PAGE.replace("1.2.3", "1.2.4")), "does not name version")
        self.assert_error(self.write([self.entry(doc="../sample.md")]), "is not a page")

    def test_a_credential_in_the_page_or_the_catalog_is_refused(self) -> None:
        token = "ghp_" + "a1B2c3D4e5F6g7H8i9J0k1L2m3N4"
        self.assert_error(self.write([self.entry()], page=PAGE + f"\nexport GH={token}\n"), "looks like a credential")
        e = self.entry()
        e["clients"]["client"]["enable"] = ["client add s -e API_KEY=abcd1234efgh -- npx -y @scope/sample@1.2.3"]
        self.assert_error(self.write([e]), "looks like a credential")
        e["clients"]["client"]["enable"] = ['client add s --header "Authorization: Bearer abcdefghijklmnop1234" @scope/sample@1.2.3']
        self.assert_error(self.write([e]), "looks like a credential")

    def test_placeholders_and_variable_names_are_not_credentials(self) -> None:
        for text in ("API_KEY=<your key>", "--bearer-token-env-var SAMPLE_TOKEN", "token: <token>", "Credentials: none"):
            with self.subTest(text=text):
                self.assertEqual(cat.secrets_in(text), [])

    def test_ids_are_unique_and_well_formed(self) -> None:
        self.assert_error(self.write([self.entry(), self.entry()]), "appears twice")
        self.assert_error(self.write([self.entry(id="Sample_One")]), "id must be")

    def test_not_run_warns_and_strict_fails(self) -> None:
        errors, warnings = self.write([self.entry(verified={"status": "not-run"})])
        self.assertEqual(errors, [])
        self.assertEqual(len(warnings), 1)
        out = io.StringIO()
        with redirect_stdout(out), redirect_stderr(io.StringIO()):
            self.assertEqual(cat.main(["--check", "--dir", str(self.dir)]), 0)
            self.assertEqual(cat.main(["--check", "--strict", "--dir", str(self.dir)]), 1)
        self.assert_error(self.write([self.entry(verified={"status": "failed"})]), "last check failed")

    def test_a_pass_names_its_date_and_every_client_version(self) -> None:
        self.assert_error(self.write([self.entry(verified__date=None)]), "verified.date")
        self.assert_error(self.write([self.entry(verified__clients={})]), "no version for client")

    def test_a_broken_catalog_is_an_error_not_a_crash(self) -> None:
        (self.dir / "catalog.json").write_text("{not json", encoding="utf-8")
        errors, _ = cat.check_catalog(self.dir)
        self.assertEqual(len(errors), 1)
        self.assert_error(self.write([], schema=2), "schema must be 1")


if __name__ == "__main__":
    unittest.main()
