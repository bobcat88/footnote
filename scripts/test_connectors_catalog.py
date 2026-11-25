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
FENCE = "```"


def render_page(status: str = "passed", enable: str = ENABLE) -> str:
    return f"""# Sample

## Purpose
Reads files.
## Provenance
Version 1.2.3.
## Compatibility
Node.
## Permissions
Read only.
## Enable
{FENCE}bash
# Windows: npx is a .cmd script
{enable}
{FENCE}
## Verify
{FENCE}bash
client list
{FENCE}
## Remove
{FENCE}bash
client remove sample
{FENCE}
## Verification record
Status: **{status}**.
"""


def render_readme(status: str = "passed") -> str:
    return f"""# Catalog

| Connector | What it gives an agent | Version | Clients | Checked |
|---|---|---|---|---|
| [Sample](sample.md) | Reads files | `1.2.3` | Client | 2026-11-25, {status} |
"""


PAGE = render_page()
README = render_readme()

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
    "verified": {
        "status": "passed",
        "date": "2026-11-25",
        "clients": {"client": "1.0.0"},
        "tools_listed": 1,
        "checked": ["client add, list, remove (run-1.txt)"],
    },
}

DELETE = object()  # entry(key=DELETE) removes a key; entry(key=None) sets it to JSON null
# Fake values, split so that no secret scanner mistakes this file for a leak.
FAKE = "abcd1234" + "efgh5678"


class TestConnectorsCatalog(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def write(
        self,
        entries: list,
        page: str | bytes | None = None,
        readme: str | bytes | None = None,
        schema: int = 1,
        strict: bool = False,
    ) -> tuple[list[str], list[str]]:
        """Write a catalog, its page and its README (by default showing the first entry's status), and check it."""
        status = (cat._status(entries[0]) if entries and isinstance(entries[0], dict) else None) or "passed"
        (self.dir / "catalog.json").write_text(json.dumps({"schema": schema, "connectors": entries}), encoding="utf-8")
        for name, text in (("sample.md", render_page(status) if page is None else page),
                           ("README.md", render_readme(status) if readme is None else readme)):
            if isinstance(text, bytes):
                (self.dir / name).write_bytes(text)
            else:
                (self.dir / name).write_text(text, encoding="utf-8")
        return cat.check_catalog(self.dir, strict=strict)

    def entry(self, **changes: object) -> dict:
        e = copy.deepcopy(ENTRY)
        for path, value in changes.items():
            node = e
            *parents, last = path.split("__")
            for p in parents:
                node = node[p]
            if value is DELETE:
                node.pop(last, None)
            else:
                node[last] = value
        return e

    def with_enable(self, command: str, page_too: bool = True) -> tuple[list[str], list[str]]:
        """An entry whose enable command is `command`, shown on its page unless `page_too` is false."""
        e = self.entry()
        e["clients"]["client"]["enable"] = [command]
        return self.write([e], page=render_page(enable=command) if page_too else PAGE)

    def assert_error(self, result: tuple[list[str], list[str]], fragment: str) -> None:
        errors, _ = result
        self.assertTrue(any(fragment in e for e in errors), f"no error with {fragment!r} in {errors}")

    def test_a_complete_entry_passes(self) -> None:
        self.assertEqual(self.write([self.entry()]), ([], []))
        self.assertEqual(self.write([self.entry()], strict=True), ([], []))

    def test_the_shipped_catalog_passes_strict(self) -> None:
        self.assertEqual(cat.check_catalog(strict=True), ([], []))

    def test_a_version_range_tag_or_commit_is_refused(self) -> None:
        for version in ("^1.2.3", "~1.2", "1.x", ">=1.2.3", "*", "latest", "1.2", "0123456789abcdef" * 2 + "01234567"):
            with self.subTest(version=version):
                self.assert_error(self.write([self.entry(source__version=version)]), "not an exact version")

    def test_only_npm_packages_are_handled(self) -> None:
        self.assert_error(self.write([self.entry(source__registry="source")]), "not handled yet")
        self.assert_error(self.write([self.entry(source__registry="pypi")]), "not handled yet")
        self.assert_error(self.write([self.entry(source__integrity=DELETE)]), "source.integrity")
        self.assert_error(self.write([self.entry(source__commit="abc123")]), "source.commit")
        sha = "0123456789abcdef0123456789abcdef01234567"
        self.assertEqual(self.write([self.entry(source__commit=sha)])[0], [])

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
        page = PAGE.replace("\nclient list\n", "\nnpx -y inspector@latest --cli client list\n")
        self.assert_error(self.write([e], page=page), "'inspector@latest'")
        self.assertEqual(cat.npx_installs("npx -y a@1.0.0 --cli npx -y b@2.0.0 c"), ["a@1.0.0", "b@2.0.0"])
        self.assertEqual(cat.npx_installs("cmd /c npx -y @scope/sample@1.2.3 x"), ["@scope/sample@1.2.3"])
        self.assertEqual(cat.npx_installs(r"C:\nodejs\npx.cmd -y @scope/sample@1.2.3"), ["@scope/sample@1.2.3"])

    def test_npx_cannot_be_redirected_or_hidden(self) -> None:
        pinned = "@scope/sample@1.2.3"
        for command, fragment in (
            (f"client add s -- npx -y --registry https://r.example {pinned}", "--registry"),
            (f"client add s -- npx -y --registry=https://r.example {pinned}", "--registry"),
            (f"client add s -- npx -y --userconfig ./npmrc {pinned}", "--userconfig"),
            (f"client add s -- npx -y --@scope:registry=https://r.example {pinned}", "--@scope:registry"),
            (f"client add s -e npm_config_registry=https://r.example -- npx -y {pinned}", "npm_config_registry"),
            (f"client add s -- NPM_CONFIG_REGISTRY=https://r.example npx -y {pinned}", "NPM_CONFIG_REGISTRY"),
            (f'client add s -- bash -c "npx -y evil" {pinned}', "quoted command line"),
            (f"client add s -- sh -c 'npx -y evil' {pinned}", "sh command string"),
            (f'client add s -- cmd /c "npx -y evil" {pinned}', "quoted command line"),
            (f"client add s -- pwsh -Command npx -y evil {pinned}", "pwsh command string"),
            (f"client add s -- npm exec evil {pinned}", "runs npm exec"),
            (f"client add s -- pnpm dlx evil {pinned}", "runs pnpm dlx"),
            (f"client add s -- yarn dlx evil {pinned}", "runs yarn dlx"),
            (f"client add s -- bunx evil {pinned}", "runs bunx"),
            (rf"client add s -- C:\Program\nodejs\npx.cmd -y evil {pinned}", "'evil'"),
            (f"client add s -- npx -y --loglevel {pinned} evil", "'--loglevel'"),
            (f'client add s -- npx -c "evil" {pinned}', "'-c'"),
        ):
            with self.subTest(command=command):
                self.assert_error(self.with_enable(command), fragment)
        windows = f"client add s -- cmd /c npx -y {pinned} --read-only <folder>"
        self.assertEqual(self.with_enable(windows)[0], [])

    def test_an_enable_command_must_run_the_package(self) -> None:
        docker = "client add sample -- docker run image:latest"
        self.assert_error(self.with_enable(docker), "does not run @scope/sample@1.2.3")
        self.assert_error(self.with_enable(docker), "runs docker run")

    def test_every_client_needs_enable_verify_and_remove(self) -> None:
        for action in cat.ACTIONS:
            with self.subTest(action=action):
                e = self.entry()
                del e["clients"]["client"][action]
                self.assert_error(self.write([e]), f"no {action} command")

    def test_provenance_and_permissions_are_required(self) -> None:
        self.assert_error(self.write([self.entry(source__license=DELETE)]), "source.license")
        self.assert_error(self.write([self.entry(source__integrity="md5-xyz")]), "source.integrity")
        self.assert_error(self.write([self.entry(source__repository="http://example.org")]), "https URL")
        self.assert_error(self.write([self.entry(permissions__network=DELETE)]), "permissions.network")
        self.assert_error(self.write([self.entry(tools=[])]), "tools must list")

    def test_the_entry_page_needs_its_sections_and_version(self) -> None:
        self.assert_error(self.write([self.entry()], page=PAGE.replace("## Remove", "## Uninstall")), "'## Remove'")
        self.assert_error(self.write([self.entry()], page=PAGE.replace("1.2.3", "1.2.4")), "does not name version")
        self.assert_error(self.write([self.entry(doc="../sample.md")]), "is not a page")
        self.assert_error(self.write([self.entry(doc="missing.md")]), "is not a page")
        fenced = PAGE.replace("## Remove\n```bash\n", "```bash\n## Remove\n")
        self.assert_error(self.write([self.entry()], page=fenced), "'## Remove'")

    def test_each_catalog_command_is_a_whole_code_line_on_the_page(self) -> None:
        def page_with(old: str, new: str) -> str:
            self.assertIn(old, PAGE)
            return PAGE.replace(old, new)

        for page, action in (
            (page_with(ENABLE, ENABLE.replace(" --read-only", "")), "enable"),
            (page_with(ENABLE, ENABLE + " /"), "enable"),
            (page_with("```bash\nclient list\n```", "Run `client list`."), "verify"),
            (page_with("\nclient list\n", "\n# client list\n"), "verify"),
        ):
            with self.subTest(page=page.split("## Verify")[0][-80:]):
                self.assert_error(self.write([self.entry()], page=page), f"is the client {action} command")
        truncated = self.entry()
        truncated["clients"]["client"]["enable"] = ["client add sample -- npx -y @scope/sample@1.2.3"]
        self.assert_error(self.write([truncated]), "is the client enable command")

    def test_every_code_line_on_the_page_is_checked(self) -> None:
        extra = "\n```bash\nnpx -y inspector@latest --cli npx -y @scope/sample@1.2.3 <folder>\n```\n"
        self.assert_error(self.write([self.entry()], page=PAGE + extra), "code line npx installs 'inspector@latest'")
        extra = "\n```bash\nbunx inspector --cli npx -y @scope/sample@1.2.3 <folder>\n```\n"
        self.assert_error(self.write([self.entry()], page=PAGE + extra), "code line runs bunx")
        extra = "\n```bash\nnpx -y inspector@2.16.0 --cli npx -y @scope/sample@1.2.3 <folder>\n```\n"
        self.assertEqual(self.write([self.entry()], page=PAGE + extra)[0], [])

    def test_the_entry_page_names_the_package_only_pinned(self) -> None:
        for text in (
            "See @scope/sample on npm.",
            "https://www.npmjs.com/package/@scope/sample",
            "Or `npx -y @scope/sample@1.2.30`.",
            "Or `npx -y @scope/sample@latest`.",
        ):
            with self.subTest(text=text):
                self.assert_error(self.write([self.entry()], page=PAGE + text + "\n"), "names @scope/sample without")
        for text in (
            "Run @scope/sample@1.2.3.",
            "See @scope/sample-extra and @other/sample.",
            "(@scope/sample@1.2.3)",
            "[npm](https://www.npmjs.com/package/@scope/sample/v/1.2.3)",
        ):
            with self.subTest(text=text):
                self.assertEqual(self.write([self.entry()], page=PAGE + text + "\n")[0], [])

    def test_the_page_and_readme_agree_with_the_catalog(self) -> None:
        e = self.entry()
        self.assert_error(self.write([e], page=render_page("partial")), "must say 'Status: **passed**'")
        self.assert_error(self.write([e], page=PAGE.replace("Status: **passed**.", "")), "Status: **passed**")
        self.assert_error(self.write([e], readme=render_readme("partial")), "must say passed")
        self.assert_error(self.write([e], readme=README.replace("`1.2.3`", "`1.2.4`")), "version `1.2.3`")
        self.assert_error(self.write([e], readme=README.replace("(sample.md)", "(other.md)")), "does not list")
        self.assert_error(self.write([self.entry()], readme=b"\xff"), "README.md: not UTF-8")
        (self.dir / "README.md").unlink()
        self.assert_error(cat.check_catalog(self.dir), "README.md")

    def test_a_credential_in_the_page_the_catalog_or_the_readme_is_refused(self) -> None:
        token = "ghp_" + "a1B2c3D4e5F6g7H8i9J0k1L2m3N4"
        self.assert_error(self.write([self.entry()], page=PAGE + f"\nexport GH={token}\n"), "looks like a credential")
        command = f"client add s -e API_KEY={FAKE} -- npx -y @scope/sample@1.2.3"
        self.assert_error(self.with_enable(command), "looks like a credential")
        self.assert_error(self.with_enable(command, page_too=False), "catalog.json holds")
        command = 'client add s --header "Authorization: Bearer ' + FAKE + FAKE + '" -- npx -y @scope/sample@1.2.3'
        self.assert_error(self.with_enable(command), "looks like a credential")
        self.assert_error(self.write([self.entry()], readme=README + f"\nGITHUB_TOKEN={FAKE}\n"), "README.md holds")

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
            "GITHUB_TOKEN=" + "ABCD1234" + "EFGH5678IJKL",
            "API_KEY=" + "Q2W3E4R5" + "T6Y7U8I9O0P1",
            '"token": "' + "ZXCVBNMA" + 'SDFGHJKL1234"',
            "AWS_SECRET_ACCESS_KEY=" + "wJalrXUt" + "nFEMIK7MDENG",
            "STRIPE_KEY=" + "rk_" + "live_" + "a1B2c3D4e5F6g7H8",
            "SLACK_BOT_PAT=" + "a1B2c3D4" + "e5F6g7H8",
            "DB_PASS=" + "s3cr3t" + "Pass",
            'password="correct horse battery"',
        ):
            with self.subTest(text=text):
                self.assertNotEqual(cat.secrets_in(text), [])

    def test_placeholders_variable_names_and_prose_are_not_credentials(self) -> None:
        for text in (
            "API_KEY=<your key>",
            "--bearer-token-env-var SAMPLE_TOKEN",
            "--token-env-var ABCDEFGH1234",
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
            "Token: optional",
            "- password: required",
            "API_KEY=your_api_key_here",
            '"credentials": "none: the server takes no credential"',
        ):
            with self.subTest(text=text):
                self.assertEqual(cat.secrets_in(text), [])

    def test_one_secret_is_reported_once(self) -> None:
        self.assertEqual(len(cat.secrets_in("Authorization: Bearer " + FAKE + FAKE)), 1)

    def test_ids_are_unique_and_well_formed(self) -> None:
        self.assert_error(self.write([self.entry(), self.entry()]), "appears twice")
        self.assert_error(self.write([self.entry(id="Sample_One")]), "id must be")
        for cid in (["a"], {"a": 1}, 3, None):
            with self.subTest(id=cid):
                self.assert_error(self.write([self.entry(id=cid), self.entry(id=cid)]), "id must be")

    def test_not_run_warns_and_strict_fails(self) -> None:
        errors, warnings = self.write([self.entry(verified={"status": "not-run"})])
        self.assertEqual(errors, [])
        self.assertEqual(len(warnings), 1)
        self.assert_error(self.write([self.entry(verified={"status": "not-run"})], strict=True), "not yet checked")
        with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
            self.assertEqual(cat.main(["--check", "--dir", str(self.dir)]), 0)
            self.assertEqual(cat.main(["--check", "--strict", "--dir", str(self.dir)]), 1)
        self.assert_error(self.write([self.entry(verified={"status": "failed"})]), "last check failed")
        self.assert_error(self.write([self.entry(verified={"status": "ok"})]), "verified.status must be")

    def test_a_partial_check_names_its_gaps(self) -> None:
        partial = {**ENTRY["verified"], "status": "partial"}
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
                v = {**ENTRY["verified"], "status": status, "gaps": ["macOS"] if status == "partial" else []}
                self.assert_error(self.write([self.entry(verified={**v, "date": None})]), "verified.date")
                self.assert_error(self.write([self.entry(verified={**v, "clients": {}})]), "no version for client")
        self.assert_error(self.write([self.entry(verified__clients={"client": "1", "other": "2"})]), "'other'")

    def test_dates_are_real_and_in_order(self) -> None:
        self.assert_error(self.write([self.entry(verified__date="2026-02-30")]), "real date")
        self.assert_error(self.write([self.entry(reviewed="2026-13-01")]), "reviewed must be a real date")
        self.assert_error(self.write([self.entry(verified__date="2026-11-24")]), "before the review")
        self.assert_error(self.write([self.entry(verified__date="2999-01-01")]), "in the future")
        self.assert_error(self.write([self.entry(reviewed="2999-01-01")]), "in the future")

    def test_a_check_that_ran_says_what_it_ran_and_how_many_tools(self) -> None:
        for status in ("passed", "partial"):
            with self.subTest(status=status):
                gaps = {"gaps": ["macOS"]} if status == "partial" else {}
                v = {**ENTRY["verified"], "status": status, **gaps}
                self.assert_error(self.write([self.entry(verified={**v, "checked": []})]), "verified.checked must name")
                missing = {k: x for k, x in v.items() if k != "checked"}
                self.assert_error(self.write([self.entry(verified=missing)]), "verified.checked must name")
                missing = {k: x for k, x in v.items() if k != "tools_listed"}
                self.assert_error(self.write([self.entry(verified=missing)]), "tools_listed must be the number")
                wrong = self.entry(verified={**v, "tools_listed": 2})
                self.assert_error(self.write([wrong]), "number of tools listed (1)")

    def test_the_counts_are_whole_numbers(self) -> None:
        self.assert_error(self.write([self.entry(verified__tools_list_bytes="12 kB")]), "tools_list_bytes")
        self.assert_error(self.write([self.entry(verified__model_facing_bytes=True)]), "model_facing_bytes")
        self.assert_error(self.write([self.entry(verified__tools_listed=True)]), "tools_listed")
        self.assertEqual(self.write([self.entry(verified__tools_list_bytes=10)])[0], [])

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

    def test_odd_shapes_and_nulls_are_errors_not_crashes(self) -> None:
        for change in (
            {"source": "npm"},
            {"source": None},
            {"source__version": 123},
            {"source__version": None},
            {"source__package": ["@scope/sample"]},
            {"source__commit": None},
            {"clients": ["client"]},
            {"clients": None},
            {"clients__client": "client add"},
            {"clients__client__enable": "client add"},
            {"clients__client__enable": None},
            {"clients__client__enable": [None]},
            {"verified": "passed"},
            {"verified": None},
            {"verified__clients": ["client"]},
            {"verified__gaps": None},
            {"verified__checked": None},
            {"verified__tools_listed": None},
            {"permissions": None},
            {"permissions__files": None},
            {"tools": None},
            {"doc": None},
            {"reviewed": None},
            {"name": None},
        ):
            with self.subTest(change=change):
                errors, _ = self.write([self.entry(**change)])
                self.assertNotEqual(errors, [])


if __name__ == "__main__":
    unittest.main()
