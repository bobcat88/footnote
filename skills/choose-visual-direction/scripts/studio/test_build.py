import json
import os
import pathlib
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, os.path.dirname(__file__))
import build  # noqa: E402


def _direction(did, image=None):
    d = {
        "id": did,
        "name": f"Dir {did}",
        "line": "line",
        "refs": [],
        "tokens": {
            "theme": "light",
            "accent": "#2552c9",
            "warmth": 0,
            "tint": 2,
            "radius": 8,
            "density": 1.0,
            "scale": 1.25,
            "display": "Figtree",
            "dweight": 600,
            "body": "Figtree",
            "motion": "subtle",
        },
    }
    if image is not None:
        d["image"] = image
    return d


class BuildStudioTest(unittest.TestCase):
    def test_embed_rejects_traversal_and_absolute_paths(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            cfg_dir = root / "cfg"
            cfg_dir.mkdir()
            outside = root / "secret.png"
            outside.write_bytes(b"PNG")
            inside = cfg_dir / "ok.png"
            inside.write_bytes(b"PNG")

            uri = build.embed("ok.png", cfg_dir)
            self.assertTrue(uri.startswith("data:image/png;base64,"))

            for bad in ("../secret.png", str(outside), "/etc/passwd"):
                with self.subTest(path=bad):
                    with self.assertRaises(SystemExit):
                        build.embed(bad, cfg_dir)

    def test_main_escapes_title_script_and_prevents_chained_expansion(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            cfg_path = root / "cfg.json"
            out_path = root / "out.html"
            project = "Demo /*CONFIG*/{} </title><script>alert(1)</script>\u2028\u2029"
            cfg = {
                "project": project,
                "kind": "app",
                "subtitle": "</script><img src=x onerror=1>\u2028\u2029",
                "directions": [_direction("A"), _direction("B")],
            }
            cfg_path.write_text(json.dumps(cfg), encoding="utf-8")

            with mock.patch.object(sys, "argv", ["build.py", str(cfg_path), str(out_path)]):
                build.main()

            html_out = out_path.read_text(encoding="utf-8")
            title_part = html_out.split("</title>", 1)[0]
            self.assertIn("&lt;/title&gt;&lt;script&gt;alert(1)&lt;/script&gt;", title_part)
            self.assertIn("/*CONFIG*/{}", title_part)
            self.assertNotIn('"directions"', title_part)

            script_tail = html_out.split("const CONFIG = ", 1)[1].split(";\n", 1)[0]
            self.assertNotIn("</script>", script_tail)
            self.assertIn("\\u003c/script>", script_tail)
            self.assertNotIn("\u2028", script_tail)
            self.assertNotIn("\u2029", script_tail)
            self.assertEqual(json.loads(script_tail)["project"], project)


if __name__ == "__main__":
    unittest.main()
