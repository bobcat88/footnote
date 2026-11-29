"""The wiki rules and the published copy: `python scripts/test_check_wiki.py`."""
import importlib.util
import tempfile
import unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location("check_wiki", Path(__file__).with_name("check_wiki.py"))
cw = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cw)

BODY = " ".join(["word"] * cw.MIN_WORDS)
BASE = "https://gitlab.com/johanproust/footnote"


def wiki(root: Path, files: dict[str, str]) -> None:
    folder = root / cw.WIKI
    folder.mkdir(parents=True)
    for name, text in files.items():
        (folder / name).write_text(text, encoding="utf-8")


def complete() -> dict[str, str]:
    files = {f"{slug}.md": f"# {slug}\n\n{BODY}\n" for slug in cw.REQUIRED}
    files["_sidebar.md"] = "\n".join(f"- [{s}]({s}.md)" for s in cw.REQUIRED) + "\n- [Site](https://example.org)\n"
    files["README.md"] = "Authors' note, not a page: [Gone](Gone.md)\n"
    return files


class Rules(unittest.TestCase):
    def check(self, files: dict[str, str], release: bool = False) -> list[str]:
        with tempfile.TemporaryDirectory() as tmp:
            wiki(Path(tmp), files)
            return cw.problems(Path(tmp), release)

    def test_complete_wiki_passes_both_modes(self):
        self.assertEqual(self.check(complete()), [])
        self.assertEqual(self.check(complete(), release=True), [])

    def test_missing_required_page(self):
        files = complete()
        del files["Privacy-and-data.md"]
        found = self.check(files)
        self.assertTrue(any("Privacy-and-data.md is missing" in p for p in found), found)

    def test_sidebar_must_list_every_page_and_only_pages(self):
        files = complete()
        files["Extra.md"] = f"# Extra\n\n{BODY}\n"
        files["_sidebar.md"] += "- [Nope](Nope.md)\n"
        found = self.check(files)
        self.assertTrue(any("Extra.md is not in _sidebar.md" in p for p in found), found)
        self.assertTrue(any("links Nope.md" in p for p in found), found)

    def test_draft_and_stub_pass_on_push_but_block_a_release(self):
        files = complete()
        files["home.md"] = f"# Home\n\n{cw.DRAFT}\n\n{BODY}\n"
        files["Install-and-update.md"] = "# Install\n\nTo do.\n"
        files["Connect-your-agent.md"] = f"{BODY}\n"
        self.assertEqual(self.check(files), [])
        found = self.check(files, release=True)
        self.assertEqual(len(found), 3, found)
        self.assertTrue(any("home.md is still a draft" in p for p in found))
        self.assertTrue(any("Install-and-update.md has under" in p for p in found))
        self.assertTrue(any("Connect-your-agent.md has no '# ' title" in p for p in found))

    def test_link_forms_the_publisher_cannot_rewrite_are_refused(self):
        for bad in ("[m]: Memory.md", "[x](home.md 'single')", "[x](home.md (paren))"):
            files = complete()
            files["home.md"] += f"\n{bad}\n"
            self.assertTrue(any("inline link" in p for p in self.check(files)), bad)
        files = complete()
        files["home.md"] += '\n[x](home.md "double") and `[m]: in code`\n'
        self.assertEqual(self.check(files), [])

    def test_sidebar_link_to_a_non_page_is_refused(self):
        files = complete()
        files["_sidebar.md"] += "- [Top](#top)\n"
        self.assertTrue(any("links #top" in p for p in self.check(files)))

    def test_code_blocks_do_not_count_as_body(self):
        files = complete()
        files["home.md"] = "# Home\n\n```text\n" + BODY + "\n```\n"
        self.assertTrue(self.check(files, release=True))


class Build(unittest.TestCase):
    def test_links_become_slugs_and_tag_pinned_urls(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            files = complete()
            files["home.md"] = (
                "# Home\n\nSee [Install](Install-and-update.md#windows), [ops](../OPERATIONS.md), "
                "[again](./Install-and-update.md), [docs](../), ![logo](../assets/logo.png), [web](https://example.org) and [top](#home).\n\n"
                "```md\n[kept](Install-and-update.md)\n```\n"
                f"Inline `[kept](Install-and-update.md)` too.\n\n{BODY}\n"
            )
            wiki(root, files)
            (root / "docs/assets").mkdir()
            out = root / "out"
            (out / ".git").mkdir(parents=True)
            (out / "Old-page.md").write_text("removed upstream", encoding="utf-8")
            written = cw.build(out, "v0.11.0", BASE, root)

            self.assertNotIn("README.md", written)
            self.assertFalse((out / "Old-page.md").exists())
            self.assertTrue((out / ".git").is_dir())
            home = (out / "home.md").read_text(encoding="utf-8")
            self.assertIn("[Install](Install-and-update#windows)", home)
            self.assertIn("[again](Install-and-update)", home)
            self.assertIn(f"[ops]({BASE}/-/blob/v0.11.0/docs/OPERATIONS.md)", home)
            self.assertIn(f"[docs]({BASE}/-/tree/v0.11.0/docs)", home)
            self.assertIn(f"![logo]({BASE}/-/raw/v0.11.0/docs/assets/logo.png)", home)
            self.assertIn("[web](https://example.org)", home)
            self.assertIn("[top](#home)", home)
            self.assertIn("```md\n[kept](Install-and-update.md)\n```", home)
            self.assertIn("`[kept](Install-and-update.md)`", home)
            sidebar = (out / "_sidebar.md").read_text(encoding="utf-8")
            self.assertIn("[home](home)", sidebar)

    def test_link_outside_the_repository_is_refused(self):
        for dest in ("../../../etc/passwd", "/a/../../x"):
            with self.assertRaises(ValueError):
                cw.rewrite(f"[x]({dest})", "home", {}, BASE, "v1.0.0")


if __name__ == "__main__":
    unittest.main()
