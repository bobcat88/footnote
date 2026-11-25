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

ENABLE = "client add sample -- npx -y @scope/sample@1.2.3 --read-only <folder>"

PAGE = f"""# Sample

## Purpose
Reads files.
## Provenance
Version 1.2.3.
## Compatibility
Node.
## Permissions
Read only.
## Enable
`{ENABLE}`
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
            "enable": [ENABLE],
            "verify": ["client list"],
            "remove": ["client remove sample"],
        }
    },
    "verified": {"status": "passed", "date": "2026-11-25", "clients": {"client": "1.0.0"}},
}

# Fake values, split so that no secret scanner mistakes this file for a leak.
FAKE = "abcd1234" + "efgh5678"


class TestConnectorsCatalog(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def write(
        self, entries: list, page: str | bytes = PAGE, schema: int = 1, strict: bool = False
    ) -> tuple[list[str], list[str]]:
        (self.dir / "catalog.json").write_text(json.dumps({"schema": schema, "connectors": entries}), encoding="utf-8")
        if isinstance(page, bytes):
            (self.dir / "sample.md").write_bytes(page)
        else:
            (self.dir / "sample.md").write_text(page, encoding="utf-8")
        return cat.check_catalog(self.dir, strict=strict)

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

    def with_enable(self, command: str, page_too: bool = True) -> tuple[list[str], list[str]]:
        """An entry whose enable command is `command`, shown on its page unless `page_too` is false."""
        e = self.entry()
        e["clients"]["client"]["enable"] = [command]
        return self.write([e], page=PAGE.replace(ENABLE, command) if page_too else PAGE)

    def assert_error(self, result: tuple[list[str], list[str]], fragment: str) -> None:
        errors, _ = result
        self.assertTrue(any(fragment in e for e in errors), f"no error with {fragment!r} in {errors}")

    def test_a_complete_entry_passes(self) -> None:
        self.assertEqual(self.write([self.entry()]), ([], []))
        self.assertEqual(self.write([self.entry()], strict=True), ([], []))

    def test_the_shipped_catalog_passes_strict(self) -> None:
        self.assertEqual(cat.check_catalog(strict=True), ([], []))

    def test_a_version_range_or_tag_is_refused(self) -> None:
        for version in ("^1.2.3", "~1.2", "1.x", ">=1.2.3", "*", "latest", "1.2"):
            with self.subTest(version=version):
                self.assert_error(self.write([self.entry(source__version=version)]), "not an exact version")

    def test_a_source_build_pins_a_full_commit(self) -> None:
        sha = "0123456789abcdef0123456789abcdef01234567"
        e = self.entry(source__version=sha, source__registry="source", source__integrity=None)
        command = f"client add sample -- npx -y @scope/sample@{sha} --read-only <folder>"
        e["clients"]["client"]["enable"] = [command]
        self.assertEqual(self.write([e], page=PAGE.replace(ENABLE, command).replace("1.2.3", sha))[0], [])
        self.assert_error(self.write([self.entry(source__registry="source")]), "not a full commit")
        self.assert_error(self.write([self.entry(source__version=sha)]), "not an exact version")
        self.assert_error(self.write([self.entry(source__commit="abc123")]), "source.commit")

    def test_a_command_that_runs_the_package_unpinned_is_refused(self) -> None:
        for command in (
            "client add sample -- npx -y @scope/sample --read-only <folder>",
            "client add sample -- npx -y @scope/sample@1.2.30 --read-only <folder>",
            "client add sample -- npx -y @scope/sample@1.2.3-rc.1 --read-only <folder>",
            "client add sample -- npx -y @scope/sample@1.2.3.4 --read-only <folder>",
            "client add sample -- npx -y @scope/sample@1.2.3 --read-only <folder> && npx -y @scope/sample",
        ):
            with self.subTest(command=command):
                self.assert_error(self.with_enable(command), "without @1.2.3")

    def test_npx_installs_only_the_pinned_package(self) -> None:
        self.assert_error(
            self.with_enable("client add s -- npx -p @scope/sample@1.2.3 -p evil@latest evil"), "'evil@latest'"
        )
        self.assert_error(self.with_enable("client add s -- npx -p @scope/sample@1.2.3 -p evil evil"), "'evil'")
        self.assert_error(self.with_enable("client add s -- npx -y evil@1.0.0 @scope/sample@1.2.3"), "also installs")
        e = self.entry()
        e["clients"]["client"]["verify"] = ["npx -y inspector@latest --cli client list"]
        page = PAGE.replace("`client list`", "`npx -y inspector@latest --cli client list`")
        self.assert_error(self.write([e], page=page), "'inspector@latest'")
        windows = "cmd /c npx -y --registry https://r.example @scope/sample@1.2.3 x"
        self.assertEqual(cat.npx_installs(windows), ["@scope/sample@1.2.3"])
        self.assertEqual(cat.npx_installs("npx -y a@1.0.0 --cli npx -y b@2.0.0 c"), ["a@1.0.0", "b@2.0.0"])

    def test_an_enable_command_must_run_the_package(self) -> None:
        docker = "client add sample -- docker run image:latest"
        self.assert_error(self.with_enable(docker), "does not run @scope/sample@1.2.3")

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
        self.assert_error(self.write([self.entry(doc="missing.md")]), "is not a page")

    def test_the_entry_page_shows_every_catalog_command_as_it_is(self) -> None:
        dropped = PAGE.replace(ENABLE, ENABLE.replace(" --read-only", ""))
        self.assert_error(self.write([self.entry()], page=dropped), "does not show the client enable command")
        self.assert_error(self.write([self.entry()], page=PAGE.replace("`client list`", "`client ls`")), "verify command")

    def test_the_entry_page_names_the_package_only_pinned(self) -> None:
        for text in (
            "See @scope/sample on npm.",
            "https://www.npmjs.com/package/@scope/sample",
            "Or `npx -y @scope/sample@1.2.30`.",
            "Or `npx -y @scope/sample@latest`.",
        ):
            with self.subTest(text=text):
                self.assert_error(self.write([self.entry()], page=PAGE + text + "\n"), "names @scope/sample without")
        for text in ("Run @scope/sample@1.2.3.", "See @scope/sample-extra and @other/sample.", "(@scope/sample@1.2.3)"):
            with self.subTest(text=text):
                self.assertEqual(self.write([self.entry()], page=PAGE + text + "\n")[0], [])

    def test_a_credential_in_the_page_or_the_catalog_is_refused(self) -> None:
        token = "ghp_" + "a1B2c3D4e5F6g7H8i9J0k1L2m3N4"
        self.assert_error(self.write([self.entry()], page=PAGE + f"\nexport GH={token}\n"), "looks like a credential")
        command = f"client add s -e API_KEY={FAKE} -- npx -y @scope/sample@1.2.3"
        self.assert_error(self.with_enable(command), "looks like a credential")
        self.assert_error(self.with_enable(command, page_too=False), "catalog.json holds")
        command = 'client add s --header "Authorization: Bearer ' + FAKE + FAKE + '" -- npx -y @scope/sample@1.2.3'
        self.assert_error(self.with_enable(command), "looks like a credential")

    def test_named_secrets_are_found(self) -> None:
        for text in (
            f"GITHUB_TOKEN={FAKE}",
            f"-e GITHUB_PERSONAL_ACCESS_TOKEN={FAKE}",
            f"OPENAI_API_KEY={FAKE}",
            "DB_PASSWORD=" + "hunter2" + "hunter2",
            f"MY_SECRET={FAKE}",
            f'"api_key": "{FAKE}"',
            f"api-key: {FAKE}",
            f"--token {FAKE}",
            f"--api-key {FAKE}",
            f"--github-token={FAKE}",
            "git clone https://user:" + "pass" + "@example.org/repo.git",
            "Authorization: Basic " + "dXNlcjpw" + "YXNz",
            "password=12345678",
        ):
            with self.subTest(text=text):
                self.assertNotEqual(cat.secrets_in(text), [])

    def test_placeholders_and_variable_names_are_not_credentials(self) -> None:
        for text in (
            "API_KEY=<your key>",
            "--bearer-token-env-var SAMPLE_TOKEN",
            "token: <token>",
            "Credentials: none",
            '"token": "SAMPLE_TOKEN"',
            "api_key: MY_API_KEY_VAR",
            "GITHUB_TOKEN=$GITHUB_TOKEN",
            "--token ${GITHUB_TOKEN}",
            "set API_KEY=%API_KEY%",
            "https://<user>:<token>@example.org",
            "ssh://git@example.org:22/repo",
            "a client's own secret mechanism",
            "about 3,042 tokens at 4 bytes per token",
            "Basic authentication is not used",
        ):
            with self.subTest(text=text):
                self.assertEqual(cat.secrets_in(text), [])

    def test_one_secret_is_reported_once(self) -> None:
        self.assertEqual(len(cat.secrets_in("Authorization: Bearer " + FAKE + FAKE)), 1)

    def test_ids_are_unique_and_well_formed(self) -> None:
        self.assert_error(self.write([self.entry(), self.entry()]), "appears twice")
        self.assert_error(self.write([self.entry(id="Sample_One")]), "id must be")
        for cid in (["a"], {"a": 1}, 3):
            with self.subTest(id=cid):
                self.assert_error(self.write([self.entry(id=cid), self.entry(id=cid)]), "id must be")

    def test_not_run_warns_and_strict_fails(self) -> None:
        errors, warnings = self.write([self.entry(verified={"status": "not-run"})])
        self.assertEqual(errors, [])
        self.assertEqual(len(warnings), 1)
        self.assert_error(self.write([self.entry(verified={"status": "not-run"})], strict=True), "not yet checked")
        out = io.StringIO()
        with redirect_stdout(out), redirect_stderr(io.StringIO()):
            self.assertEqual(cat.main(["--check", "--dir", str(self.dir)]), 0)
            self.assertEqual(cat.main(["--check", "--strict", "--dir", str(self.dir)]), 1)
        self.assert_error(self.write([self.entry(verified={"status": "failed"})]), "last check failed")
        self.assert_error(self.write([self.entry(verified={"status": "ok"})]), "verified.status must be")

    def test_a_partial_check_names_its_gaps(self) -> None:
        partial = {"status": "partial", "date": "2026-11-25", "clients": {"client": "1.0.0"}}
        self.assert_error(self.write([self.entry(verified=partial)]), "must name what was not run")
        self.assert_error(self.write([self.entry(verified={**partial, "gaps": [""]})]), "verified.gaps must be")
        self.assert_error(self.write([self.entry(verified={**partial, "gaps": "macOS"})]), "verified.gaps must be")
        with_gaps = {**partial, "gaps": ["macOS and Linux"]}
        self.assertEqual(self.write([self.entry(verified=with_gaps)], strict=True), ([], []))
        with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
            self.assertEqual(cat.main(["--check", "--strict", "--dir", str(self.dir)]), 0)
        self.assert_error(self.write([self.entry(verified__gaps=["macOS"])]), "partial, not passed")

    def test_a_check_names_its_date_and_every_client_version(self) -> None:
        for status in ("passed", "partial"):
            with self.subTest(status=status):
                gaps = ["macOS"] if status == "partial" else []
                v = {"status": status, "gaps": gaps}
                self.assert_error(self.write([self.entry(verified={**v, "clients": {"client": "1"}})]), "verified.date")
                self.assert_error(self.write([self.entry(verified={**v, "date": "2026-11-25"})]), "no version for client")
        self.assert_error(self.write([self.entry(verified__clients={"client": "1", "other": "2"})]), "'other'")

    def test_the_counts_are_whole_numbers_and_match_the_tools(self) -> None:
        self.assert_error(self.write([self.entry(verified__tools_list_bytes="12 kB")]), "tools_list_bytes")
        self.assert_error(self.write([self.entry(verified__model_facing_bytes=True)]), "model_facing_bytes")
        self.assert_error(self.write([self.entry(verified__tools_listed=2)]), "tools names 1")
        self.assertEqual(self.write([self.entry(verified__tools_listed=1, verified__tools_list_bytes=10)])[0], [])

    def test_a_broken_catalog_is_an_error_not_a_crash(self) -> None:
        (self.dir / "catalog.json").write_text("{not json", encoding="utf-8")
        errors, _ = cat.check_catalog(self.dir)
        self.assertEqual(len(errors), 1)
        self.assert_error(self.write([], schema=2), "schema must be 1")
        for top in ("[]", '"catalog"', "3", "null"):
            with self.subTest(top=top):
                (self.dir / "catalog.json").write_text(top, encoding="utf-8")
                self.assert_error(cat.check_catalog(self.dir), "must be a JSON object")
        (self.dir / "catalog.json").write_bytes(b'{"schema": 1, "connectors": [{"name": "caf\xe9"}]}')
        self.assert_error(cat.check_catalog(self.dir), "not UTF-8")
        self.assert_error(cat.check_catalog(self.dir / "missing"), "catalog.json")

    def test_a_broken_page_is_an_error_not_a_crash(self) -> None:
        self.assert_error(self.write([self.entry(doc="sample\x00.md")]), "is not a page")
        self.assert_error(self.write([self.entry(doc="sub/sample.md")]), "is not a page")
        self.assert_error(self.write([self.entry()], page=PAGE.encode("utf-8") + b"\xff\xfe"), "is not UTF-8")
        self.assert_error(self.write([self.entry(doc=["sample.md"])]), "missing doc")

    def test_odd_shapes_are_errors_not_crashes(self) -> None:
        for change in (
            {"source": "npm"},
            {"source__version": 123},
            {"source__package": ["@scope/sample"]},
            {"clients": ["client"]},
            {"clients__client": "client add"},
            {"clients__client__enable": "client add"},
            {"verified": "passed"},
            {"verified__clients": ["client"]},
            {"permissions": None},
        ):
            with self.subTest(change=change):
                errors, _ = self.write([self.entry(**change)])
                self.assertNotEqual(errors, [])


if __name__ == "__main__":
    unittest.main()
