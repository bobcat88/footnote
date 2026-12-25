#!/usr/bin/env python3
"""Unit tests for scripts/skills_catalog.py."""

from __future__ import annotations

import io
import json
import os
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import skills_catalog as cat


def _write_skill(
    root: Path,
    name: str,
    *,
    description: str = '"Use when testing a skill: checks validation, hashes and review status."',
    license_id: str = "MIT",
    theme: str | None = "engineering",
    body: str = "# Demo skill\n\n- Check [guide](references/guide.md).\n",
    extra_files: dict[str, str] | None = None,
    sources_body: str = "# demo: sources\n\n## Field evidence\n- Verified on fixture.\n",
    stamp_hash: str | None = "AUTO",
    reviewed: str = "2026-11-25",
    proof_status: str | None = None,
) -> Path:
    skill_dir = root / name
    skill_dir.mkdir(parents=True, exist_ok=True)
    fm_lines = [
        "---",
        f"name: {name}",
        f"description: {description}",
    ]
    if license_id:
        fm_lines.append(f"license: {license_id}")
    if theme:
        fm_lines.append(f"theme: {theme}")
    fm_lines.append("---")
    (skill_dir / "SKILL.md").write_bytes(("\n".join(fm_lines) + "\n\n" + body).encode("utf-8"))

    files = extra_files if extra_files is not None else {"references/guide.md": "# Guide\n"}
    for rel, content in files.items():
        p = skill_dir / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_bytes(content.encode("utf-8"))

    if stamp_hash == "AUTO":
        digest, _ = cat.compute_skill_sha256(skill_dir)
        actual_hash = digest[:16]
    else:
        actual_hash = stamp_hash

    if sources_body is not None:
        sfm = ["---"]
        if actual_hash is not None:
            sfm.append(f"skill_hash: {actual_hash}")
        if reviewed:
            sfm.append(f"reviewed: {reviewed}")
        if proof_status:
            sfm.append(f"proof_status: {proof_status}")
        sfm.append("---")
        (skill_dir / "_sources.md").write_text("\n".join(sfm) + "\n" + sources_body, encoding="utf-8")

    return skill_dir


class TestSkillsCatalog(unittest.TestCase):
    def test_deterministic_hash_ignores_maintainer_files_and_crlf(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            lf_dir = _write_skill(
                base / "a",
                "demo-skill",
                body="# Demo\n\n- line 1\n- line 2\n",
                extra_files={"references/guide.md": "hello\nworld\n", "_notes.md": "private A"},
            )
            crlf_dir = _write_skill(
                base / "b",
                "demo-skill",
                body="# Demo\r\n\r\n- line 1\r\n- line 2\r\n",
                extra_files={"references/guide.md": "hello\r\nworld\r\n", "_notes.md": "private B"},
            )
            h_lf, files_lf = cat.compute_skill_sha256(lf_dir)
            h_crlf, files_crlf = cat.compute_skill_sha256(crlf_dir)
            self.assertEqual(h_lf, h_crlf)
            self.assertEqual(len(h_lf), 64)
            self.assertEqual(files_lf, ["SKILL.md", "references/guide.md"])
            self.assertEqual(files_crlf, ["SKILL.md", "references/guide.md"])

    def test_write_and_check_roundtrip_and_drift_detection(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            skills_dir = Path(tmp) / "skills"
            _write_skill(
                skills_dir,
                "alpha-check",
                theme="engineering",
                extra_files={
                    "references/guide.md": "# Guide\n",
                    "scripts/check/check.mjs": "console.log('ok');\n",
                    "scripts/check/tests/check.test.mjs": "// test\n",
                },
            )
            _write_skill(
                skills_dir,
                "beta-style",
                theme="ui-design",
                body="# Beta\n\n- Plain rules.\n",
                extra_files={},
                sources_body="# beta: sources\n\n- Primary spec.\n",
            )
            output = skills_dir / "catalog.json"

            ok, _ = cat.write_catalog(skills_dir, output)
            self.assertTrue(ok)
            self.assertTrue(output.is_file())

            ok_check, msgs = cat.check_catalog(skills_dir, output)
            self.assertTrue(ok_check, msgs)

            data = json.loads(output.read_text(encoding="utf-8"))
            self.assertEqual(data["skill_count"], 2)
            self.assertEqual(data["themes"], {"engineering": 1, "ui-design": 1})
            by_name = {s["name"]: s for s in data["skills"]}
            self.assertEqual(by_name["alpha-check"]["proof_status"], "field-evidence")
            self.assertEqual(by_name["alpha-check"]["scripts"], ["scripts/check/check.mjs"])
            self.assertEqual(by_name["alpha-check"]["references"], ["references/guide.md"])
            self.assertEqual(by_name["beta-style"]["proof_status"], "sourced-baseline")
            self.assertTrue(by_name["beta-style"]["security_review"]["source_hash_matches"])

            # Hand-editing catalog.json must be caught by --check.
            output.write_text(output.read_text(encoding="utf-8") + "\n", encoding="utf-8")
            ok_drift, drift_msgs = cat.check_catalog(skills_dir, output)
            self.assertFalse(ok_drift)
            self.assertTrue(any("C3-out-of-date" in m for m in drift_msgs))

    def test_rejects_unquoted_yaml_colon_space(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            skills_dir = Path(tmp) / "skills"
            _write_skill(
                skills_dir,
                "bad-yaml",
                description="Use when checking YAML: unquoted colon space breaks strict parsers.",
                extra_files={},
                body="# Bad\n",
            )
            _, findings = cat.generate_catalog(skills_dir)
            codes = {f.code for f in findings}
            self.assertIn("S1-frontmatter", codes)

    def test_rejects_stale_sources_reserved_theme_link_escape_and_disallowed_license(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            skills_dir = Path(tmp) / "skills"
            _write_skill(
                skills_dir,
                "broken-skill",
                theme="agent",
                license_id="GPL-3.0",
                body="# Broken\n\nSee [secret](../../README.md) and [missing](references/nope.md).\n",
                extra_files={},
                stamp_hash="0000000000000000",
            )
            _, findings = cat.generate_catalog(skills_dir)
            codes = {f.code for f in findings}
            self.assertIn("C1-theme", codes)
            self.assertIn("S1-license", codes)
            self.assertIn("SEC-link-escape", codes)
            self.assertIn("S3-link", codes)
            self.assertIn("S4-stale", codes)

    def test_rejects_unexpected_subdir_and_hidden_bidi_unicode(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            skills_dir = Path(tmp) / "skills"
            _write_skill(
                skills_dir,
                "sneaky-skill",
                body="# Sneaky\n\nHidden \u202e override.\n",
                extra_files={"random_dir/file.txt": "nope\n"},
            )
            _, findings = cat.generate_catalog(skills_dir)
            codes = {f.code for f in findings}
            self.assertIn("S0-layout", codes)
            self.assertIn("SEC-unicode", codes)

    def test_rejects_symlinks_and_never_hashes_them(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            outside_file = base / "secret.txt"
            outside_file.write_text("top-secret\n", encoding="utf-8")
            outside_dir = base / "outside-dir"
            outside_dir.mkdir()
            (outside_dir / "nested.md").write_text("# Nested\n", encoding="utf-8")

            skills_dir = base / "skills"
            skill_dir = _write_skill(
                skills_dir,
                "symlink-skill",
                body="# Symlink test\n\n- Check [guide](references/guide.md).\n",
                extra_files={"references/guide.md": "# Guide\n"},
            )
            baseline_hash, baseline_files = cat.compute_skill_sha256(skill_dir)

            file_link = skill_dir / "references" / "linked.md"
            dir_link = skill_dir / "references" / "linked-dir"
            try:
                os.symlink(outside_file, file_link)
                os.symlink(outside_dir, dir_link, target_is_directory=True)
            except OSError as exc:
                self.skipTest(f"symlinks unavailable in this environment: {exc}")

            after_hash, after_files = cat.compute_skill_sha256(skill_dir)
            self.assertEqual(after_hash, baseline_hash)
            self.assertEqual(after_files, baseline_files)

            _, findings = cat.generate_catalog(skills_dir)
            symlink_findings = [f for f in findings if f.code == "SEC-symlink"]
            messages = [f.message for f in symlink_findings]
            self.assertEqual(len(symlink_findings), 2, messages)
            self.assertTrue(any("references/linked.md" in m for m in messages), messages)
            self.assertTrue(any("references/linked-dir" in m for m in messages), messages)

            # A symlinked skill directory itself must also be rejected.
            link_skills_dir = base / "skills-root-link"
            link_skills_dir.mkdir()
            os.symlink(outside_dir, link_skills_dir / "linked-skill", target_is_directory=True)
            _, dir_findings = cat.generate_catalog(link_skills_dir)
            self.assertIn("SEC-symlink", {f.code for f in dir_findings})

    def test_markdown_link_scheme_allowlist(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            skills_dir = Path(tmp) / "skills"
            _write_skill(
                skills_dir,
                "allowed-links",
                body=(
                    "# Allowed\n\n"
                    "- [Web](http://example.com)\n"
                    "- [Secure](https://example.com/docs#section)\n"
                    "- [Upper](HTTPS://EXAMPLE.COM/spec)\n"
                    "- [Mail](mailto:dev@example.com)\n"
                    "- [Local](references/guide.md)\n"
                ),
                extra_files={"references/guide.md": "# Guide\n"},
            )
            _, ok_findings = cat.generate_catalog(skills_dir)
            self.assertEqual(ok_findings, [])

        with tempfile.TemporaryDirectory() as tmp:
            skills_dir = Path(tmp) / "skills"
            _write_skill(
                skills_dir,
                "bad-schemes",
                body=(
                    "# Bad schemes\n\n"
                    "- [File](file:///etc/passwd)\n"
                    "- [JS](javascript:alert(1))\n"
                    "- [MixedJS](JavaScript:void(0))\n"
                    "- [Data](data:text/html,<h1>x</h1>)\n"
                    "- [FTP](ftp://example.com/archive.tar.gz)\n"
                    "- [Angle](<javascript:alert(2)>)\n"
                ),
                extra_files={},
            )
            _, findings = cat.generate_catalog(skills_dir)
            scheme_findings = [f for f in findings if f.code == "SEC-link-scheme"]
            self.assertEqual(len(scheme_findings), 6, scheme_findings)
            joined = "\n".join(f.message for f in scheme_findings)
            for scheme in ("file:", "javascript:", "data:", "ftp:"):
                self.assertIn(scheme, joined)

    def test_cli_check_and_json_modes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            skills_dir = Path(tmp) / "skills"
            _write_skill(
                skills_dir,
                "cli-skill",
                body="# CLI\n\n- Check.\n",
                extra_files={},
                proof_status="measured",
            )
            out_buf = io.StringIO()
            with redirect_stdout(out_buf):
                rc_write = cat.main(["--write", "--skills-dir", str(skills_dir)])
            self.assertEqual(rc_write, 0)

            chk_buf = io.StringIO()
            with redirect_stdout(chk_buf):
                rc_check = cat.main(["--check", "--skills-dir", str(skills_dir)])
            self.assertEqual(rc_check, 0)
            self.assertIn("OK:", chk_buf.getvalue())

            json_buf = io.StringIO()
            with redirect_stdout(json_buf):
                rc_json = cat.main(["--json", "--skills-dir", str(skills_dir)])
            self.assertEqual(rc_json, 0)
            parsed = json.loads(json_buf.getvalue())
            self.assertEqual(parsed["skills"][0]["proof_status"], "measured")

    def test_repo_catalog_is_valid_and_in_sync(self) -> None:
        ok, msgs = cat.check_catalog(cat.DEFAULT_SKILLS_DIR, cat.DEFAULT_OUTPUT)
        self.assertTrue(ok, "\n".join(msgs))
        err_buf = io.StringIO()
        out_buf = io.StringIO()
        with redirect_stdout(out_buf), redirect_stderr(err_buf):
            rc = cat.main(["--check"])
        self.assertEqual(rc, 0, err_buf.getvalue())


if __name__ == "__main__":
    unittest.main()
