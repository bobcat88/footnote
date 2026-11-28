import unittest
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
import audit_deps


SYNTHETIC_META = {
    "workspace_members": ["ws@0.1.0"],
    "packages": [
        {
            "id": "ws@0.1.0",
            "name": "ws",
            "version": "0.1.0",
            "license": "Apache-2.0",
            "targets": [{"kind": ["bin"]}],
            "dependencies": [
                {"name": "alpha", "req": "^1", "optional": False, "uses_default_features": True, "features": []},
                {"name": "beta", "req": "^2", "optional": True, "uses_default_features": False, "features": ["std"]},
            ],
        },
        {
            "id": "alpha@1.0.0",
            "name": "alpha",
            "version": "1.0.0",
            "license": "MIT",
            "targets": [{"kind": ["lib"]}],
            "dependencies": [],
        },
        {
            "id": "beta@2.0.0",
            "name": "beta",
            "version": "2.0.0",
            "license": "MIT OR Apache-2.0",
            "targets": [{"kind": ["proc-macro"]}],
            "dependencies": [],
        },
        {
            "id": "dup@0.1.0",
            "name": "dup",
            "version": "0.1.0",
            "license": "MIT",
            "targets": [{"kind": ["lib"]}],
            "dependencies": [],
        },
        {
            "id": "dup@0.2.0",
            "name": "dup",
            "version": "0.2.0",
            "license": "MPL-2.0",
            "targets": [{"kind": ["custom-build"]}],
            "dependencies": [],
        },
        {
            "id": "memchr@2.8.3",
            "name": "memchr",
            "version": "2.8.3",
            "license": "Unlicense OR MIT",
            "targets": [{"kind": ["lib"]}],
            "dependencies": [],
        },
    ],
    "resolve": {
        "nodes": [
            {
                "id": "ws@0.1.0",
                "features": [],
                "deps": [
                    {"pkg": "alpha@1.0.0", "dep_kinds": [{"kind": None}]},
                    {"pkg": "beta@2.0.0", "dep_kinds": [{"kind": None}]},
                ],
            },
            {"id": "alpha@1.0.0", "features": [], "deps": [{"pkg": "dup@0.1.0", "dep_kinds": [{"kind": None}]}, {"pkg": "memchr@2.8.3", "dep_kinds": [{"kind": None}]}]},
            {"id": "beta@2.0.0", "features": [], "deps": [{"pkg": "dup@0.2.0", "dep_kinds": [{"kind": None}]}]},
        ]
    },
}


class AuditDepsTest(unittest.TestCase):
    def test_analyze_metadata_detects_duplicates_macros_and_licenses(self):
        rep = audit_deps.analyze_metadata(SYNTHETIC_META, root=None)
        self.assertEqual(rep["duplicate_count"], 1)
        self.assertEqual(rep["duplicates"][0]["name"], "dup")
        self.assertEqual(rep["duplicates"][0]["versions"], ["0.1.0", "0.2.0"])
        self.assertEqual(rep["proc_macros"], ["beta 2.0.0"])
        self.assertEqual(rep["build_scripts_count"], 1)
        self.assertEqual(len(rep["non_permissive"]), 1)
        self.assertEqual(rep["non_permissive"][0]["name"], "dup")
        self.assertEqual(rep["non_permissive"][0]["parents"], ["beta"])
        self.assertTrue(any(p[0] == "memchr" for p in rep["promotable_in_tree"]))
        md = audit_deps.render_markdown(rep, repo_warnings=["Sample warning"])
        self.assertIn("`dup`", md)
        self.assertIn("`beta 2.0.0`", md)
        self.assertIn("Non-Permissive", md)
        self.assertIn("memchr 2.8.3", md)
        self.assertIn("Sample warning", md)


if __name__ == "__main__":
    unittest.main()
