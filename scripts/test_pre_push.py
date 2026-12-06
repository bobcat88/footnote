"""The pre-push decision: `python scripts/test_pre_push.py`."""
import importlib.util
import unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location("pre_push", Path(__file__).with_name("pre_push.py"))
pp = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pp)

SHA = "a" * 40


def decide(**kw):
    args = dict(changed=["src/main.rs"], behind_main=False, tree="t1", passed=set(), head=SHA, dirty=False,
                skip_requested=False)
    args.update(kw)
    return pp.decide(SHA, **args)[0]


class Decide(unittest.TestCase):
    def test_docs_only_needs_no_run(self):
        self.assertEqual(decide(changed=["README.md", "docs/adr/0002-x.md"], behind_main=True, dirty=True), 0)

    def test_compiled_markdown_is_code(self):
        self.assertFalse(pp.is_docs_only(["rules/lean/LEAN-B.md"]))
        self.assertFalse(pp.is_docs_only(["skills/x/SKILL.md"]))
        self.assertFalse(pp.is_docs_only([]))

    def test_code_runs_the_gate(self):
        self.assertEqual(decide(), pp.RUN_GATE)

    def test_tree_that_passed_is_not_rerun(self):
        self.assertEqual(decide(passed={"t1"}, head="b" * 40, dirty=True), 0)

    def test_skip_is_refused_for_code(self):
        self.assertEqual(decide(skip_requested=True), 1)

    def test_branch_behind_main_is_refused(self):
        self.assertEqual(decide(behind_main=True, passed={"t1"}), 1)

    def test_other_commit_or_dirty_tree_is_refused(self):
        self.assertEqual(decide(head="b" * 40), 1)
        self.assertEqual(decide(dirty=True), 1)


if __name__ == "__main__":
    unittest.main()
