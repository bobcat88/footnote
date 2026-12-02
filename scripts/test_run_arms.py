#!/usr/bin/env python3
"""Unit tests for scripts/code_mode_bench/run_arms.py (no network, no model calls)."""

import contextlib
import io
import json
import os
import subprocess
import sys
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))

from code_mode_bench import check, run_arms  # noqa: E402

DOC = check.load_doc()
SKILL = run_arms.SKILL_PATH.read_text(encoding="utf-8")
C0_CORRECT = json.dumps({"items": [{"symbol": "compute_fee", "file": "src/billing.rs", "line": 431}]})
C0_WRONG = json.dumps({"items": [{"symbol": "compute_fee", "file": "src/billing.rs", "line": 436}]})


def canned(result_text: str, **extra) -> str:
    payload = {
        "type": "result", "subtype": "success", "is_error": False, "result": result_text,
        "num_turns": 4, "total_cost_usd": 0.0021,
        "usage": {"input_tokens": 120, "cache_read_input_tokens": 9000,
                  "cache_creation_input_tokens": 3000, "output_tokens": 210},
    }
    payload.update(extra)
    return json.dumps(payload)


def opts(**over) -> dict:
    base = {"doc": DOC, "skill_text": SKILL, "model": run_arms.DEFAULT_MODEL, "claude": "claude",
            "bin": "footnote", "max_usd": 0.25, "max_seconds": 60, "fixture": None}
    base.update(over)
    return base


def spec(task="C0_control", arm="A", run=1) -> dict:
    t = check.resolve(DOC, task)
    return {"task": task, "arm": arm, "run": run, "prompt": run_arms.build_prompt(t, DOC, 12)}


class DryRunTests(unittest.TestCase):
    def test_dry_run_makes_zero_runner_calls(self) -> None:
        calls = []

        def fail_if_called(*args, **kwargs):
            calls.append((args, kwargs))
            raise AssertionError("dry run must not start a process")

        out = io.StringIO()
        with mock.patch.object(run_arms, "subprocess_runner", side_effect=fail_if_called), \
                mock.patch.object(subprocess, "run", side_effect=fail_if_called), \
                contextlib.redirect_stdout(out):
            code = run_arms.main(["--dry-run", "--runs", "3", "--arms", "A,B"])
        self.assertEqual(code, 0)
        self.assertEqual(calls, [])
        text = out.getvalue()
        self.assertIn("DRY RUN: no calls made. 42 planned calls", text)
        self.assertIn("Estimated spend (ESTIMATE, not measured)", text)


class CommandTests(unittest.TestCase):
    def test_arm_a_has_no_skill_and_isolated_settings(self) -> None:
        plan = run_arms.prepare(spec(arm="A"), Path("/w"), opts())
        argv = plan["argv"]
        self.assertNotIn("--append-system-prompt", argv)
        self.assertEqual(argv[argv.index("--setting-sources") + 1], "")
        self.assertEqual(argv[argv.index("--tools") + 1], "Bash")
        self.assertIn("--strict-mcp-config", argv)
        self.assertIn("--no-session-persistence", argv)
        self.assertEqual(argv[argv.index("--output-format") + 1], "stream-json")
        self.assertIn("--verbose", argv)
        self.assertEqual(plan["timeout"], 60)

    def test_arm_b_appends_the_skill(self) -> None:
        argv = run_arms.prepare(spec(arm="B"), Path("/w"), opts())["argv"]
        self.assertEqual(argv[argv.index("--append-system-prompt") + 1], SKILL)

    def test_arm_bp_installs_skill_and_does_not_mention_it(self) -> None:
        plan = run_arms.prepare(spec(arm="Bp"), Path("/w"), opts())
        self.assertNotIn("--append-system-prompt", plan["argv"])
        installed = [p for p in plan["files"] if p.name == "SKILL.md"]
        self.assertEqual(len(installed), 1)
        self.assertNotIn("chain-footnote-calls", spec(arm="Bp")["prompt"])

    def test_only_bash_and_footnote_mcp_are_allowed(self) -> None:
        argv = run_arms.prepare(spec(), Path("/w"), opts())["argv"]
        allowed = argv[argv.index("--allowedTools") + 1:argv.index("--allowedTools") + 3]
        self.assertEqual(allowed, ["Bash", "mcp__footnote"])
        mcp = [p for p in run_arms.prepare(spec(), Path("/w"), opts())["files"]][0]
        config = json.loads(run_arms.prepare(spec(), Path("/w"), opts())["files"][mcp])
        self.assertEqual(list(config["mcpServers"]), ["footnote"])
        self.assertIn("--db", config["mcpServers"]["footnote"]["args"])

    def test_prepare_isolates_state_dir_policy_and_parser(self) -> None:
        work = Path("/w")
        plan = run_arms.prepare(spec(), work, opts())
        expected_env = {
            "FOOTNOTE_STATE_DIR": str(work / "state"),
            "FOOTNOTE_POLICY_FILE": str(work / "no-policy.json"),
            "FOOTNOTE_CODE_PARSER": "1",
        }
        self.assertEqual(plan["env"], expected_env)
        mcp = next(iter(plan["files"]))
        config = json.loads(plan["files"][mcp])
        self.assertEqual(config["mcpServers"]["footnote"]["env"], expected_env)


class ParseAndGradeTests(unittest.TestCase):
    def test_fake_runner_json_parses_into_fields(self) -> None:
        def fake(argv, cwd, timeout, stdin):
            return canned(C0_CORRECT)

        rec = run_arms.run_one(spec(), fake, opts())
        self.assertEqual(rec["turns"], 4)
        self.assertEqual(rec["input_tokens"], 120)
        self.assertEqual(rec["cache_read_tokens"], 9000)
        self.assertEqual(rec["cache_write_tokens"], 3000)
        self.assertEqual(rec["output_tokens"], 210)
        self.assertAlmostEqual(rec["cost_usd"], 0.0021)
        self.assertIsNone(rec["tool_calls"])  # no message list in the canned result
        self.assertIsNone(rec["error"])
        self.assertNotIn("result", rec)

    def test_accepted_comes_from_the_checker(self) -> None:
        right = run_arms.run_one(spec(), lambda *a: canned(C0_CORRECT), opts())
        wrong = run_arms.run_one(spec(), lambda *a: canned(C0_WRONG), opts())
        self.assertTrue(right["accepted"])
        self.assertFalse(wrong["accepted"])
        self.assertIn("missing", wrong["reason"])

    def test_fenced_json_is_parsed_with_symbols_and_still_rejects_wrong_items(self) -> None:
        task = check.resolve(DOC, "C0_control")
        fenced_ok = f"Here is the lookup result:\n```json\n{C0_CORRECT}\n```\n"
        fenced_bad = f"```json\n{C0_WRONG}\n```"
        ok, _ = check.grade(task, fenced_ok)
        bad, reason = check.grade(task, fenced_bad)
        self.assertTrue(ok)
        self.assertFalse(bad)
        self.assertIn("missing", reason)

    def test_tool_calls_counted_from_messages_when_present(self) -> None:
        data = {"messages": [{"role": "assistant", "content": [
            {"type": "tool_use"}, {"type": "text"}, {"type": "tool_use"}]}]}
        self.assertEqual(run_arms.count_tool_calls(data), 2)
        self.assertIsNone(run_arms.count_tool_calls({}))

    def test_stream_json_parses_result_and_dedupes_tool_calls(self) -> None:
        stream = "\n".join([
            json.dumps({"type": "system", "subtype": "init"}),
            json.dumps({"type": "assistant", "message": {"role": "assistant", "content": [
                {"type": "tool_use", "id": "t1", "name": "Bash", "input": {}},
                {"type": "tool_use", "id": "t2", "name": "Bash", "input": {}},
            ]}}),
            json.dumps({"type": "assistant", "message": {"role": "assistant", "content": [
                {"type": "tool_use", "id": "t1", "name": "Bash", "input": {}},
                {"type": "text", "text": "done"},
            ]}}),
            canned(C0_CORRECT),
        ])
        parsed = run_arms.parse_result(stream)
        self.assertEqual(parsed["tool_calls"], 2)
        self.assertEqual(parsed["turns"], 4)
        self.assertAlmostEqual(parsed["cost_usd"], 0.0021)
        self.assertEqual(parsed["result"], C0_CORRECT)

    def test_error_result_is_not_accepted(self) -> None:
        rec = run_arms.run_one(spec(), lambda *a: canned(C0_CORRECT, is_error=True), opts())
        self.assertFalse(rec["accepted"])
        self.assertEqual(rec["error"], "claude reported is_error")

    def test_timeout_is_recorded_not_raised(self) -> None:
        def slow(*a):
            raise subprocess.TimeoutExpired(cmd="claude", timeout=60)

        rec = run_arms.run_one(spec(), slow, opts())
        self.assertFalse(rec["accepted"])
        self.assertEqual(rec["error"], "timeout after 60s")


FIXTURE_STUB = Path(__file__).resolve().parent  # existing path; the guard refuses before any use


class ApprovalGuardTests(unittest.TestCase):
    def test_live_run_refused_without_approval(self) -> None:
        env = {k: v for k, v in os.environ.items() if k != "FOOTNOTE_BENCH_APPROVED"}
        err = io.StringIO()
        with mock.patch.dict(os.environ, env, clear=True), \
                mock.patch.object(subprocess, "run", side_effect=AssertionError("no call")), \
                contextlib.redirect_stderr(err):
            code = run_arms.main(["--runs", "1", "--arms", "A", "--tasks", "C0_control",
                                  "--fixture", str(FIXTURE_STUB)])
        self.assertEqual(code, 2)
        self.assertIn("maintainer approves the spend", err.getvalue())

    def test_live_run_refused_without_fixture(self) -> None:
        err = io.StringIO()
        with mock.patch.dict(os.environ, {"FOOTNOTE_BENCH_APPROVED": "1"}), \
                mock.patch.object(subprocess, "run", side_effect=AssertionError("no call")), \
                contextlib.redirect_stderr(err):
            code = run_arms.main(["--runs", "1", "--arms", "A", "--tasks", "C0_control"])
        self.assertEqual(code, 2)
        self.assertIn("--fixture", err.getvalue())


class BootstrapTests(unittest.TestCase):
    def test_b_cheaper_gives_negative_interval(self) -> None:
        # Same acceptance, B costs half of A on every paired run.
        pairs = [(1.0, 1, 0.5, 1), (1.2, 1, 0.6, 1), (0.9, 1, 0.45, 1), (1.1, 1, 0.55, 1)]
        boot = run_arms.paired_bootstrap(pairs, resamples=500)
        # A: 4.2 USD over 4 accepted = 1.05 per accepted; B: 2.1 over 4 = 0.525; diff -0.525.
        self.assertAlmostEqual(boot["point"], -0.525)
        self.assertLess(boot["hi"], 0)

    def test_b_more_expensive_gives_positive_interval(self) -> None:
        pairs = [(0.5, 1, 1.0, 1), (0.6, 1, 1.2, 1), (0.45, 1, 0.9, 1), (0.55, 1, 1.1, 1)]
        boot = run_arms.paired_bootstrap(pairs, resamples=500)
        self.assertGreater(boot["point"], 0)
        self.assertGreater(boot["lo"], 0)

    def test_decision_requires_ci_below_zero_and_no_acceptance_drop(self) -> None:
        cheap = {"lo": -0.2, "hi": -0.05, "point": -0.1}
        summary = {"A": {"acceptance": 0.8}, "B": {"acceptance": 0.8}}
        self.assertTrue(run_arms.decide(summary, cheap)[0])
        summary["B"]["acceptance"] = 0.6
        self.assertFalse(run_arms.decide(summary, cheap)[0])
        self.assertFalse(run_arms.decide(summary, {"lo": -0.2, "hi": 0.01, "point": -0.1})[0])


if __name__ == "__main__":
    unittest.main()
