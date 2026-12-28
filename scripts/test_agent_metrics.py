#!/usr/bin/env python3
"""Unit tests for scripts/agent_metrics.py (no network)."""

import unittest

from agent_metrics import analyze, normalize_item, parse_signature


class AgentMetricsTests(unittest.TestCase):
    def test_gitlab_payloads_are_bucketed(self) -> None:
        issue = normalize_item(
            {"labels": ["agent:claude"], "description": "Parent: #5\n\n**Claude Code · Opus**", "state": "closed",
             "updated_at": "2026-01-01"},
            False,
        )
        wont = normalize_item({"labels": ["wontfix"], "state": "closed"}, False)
        mr = normalize_item({"labels": [], "state": "merged"}, True)
        self.assertEqual(issue["state"], "closed")
        self.assertEqual(wont["state_reason"], "not_planned")
        by_family, _ = analyze([issue, wont, mr])
        self.assertEqual(by_family["claude"]["issues_completed"], 1)
        self.assertEqual(by_family["claude"]["missing_parent"], 0)
        self.assertEqual(by_family["unattributed"]["issues_not_planned"], 1)
        self.assertEqual(by_family["unattributed"]["prs_closed_or_merged"], 1)

    def test_parse_signature_requires_known_agents(self) -> None:
        self.assertIsNone(parse_signature("**Phase 1 - Setup**\n\nSome notes."))
        self.assertIsNone(parse_signature("**Quick-win**\n"))
        self.assertIsNone(parse_signature("**Note - see above**"))
        self.assertIsNone(parse_signature("**Antigravity · <Model>**"))
        self.assertEqual(parse_signature("**Claude Code · Opus**"), ("Claude Code", "Opus"))
        self.assertEqual(
            parse_signature("Body\n\n**Antigravity · Gemini 4 Neon (High)**\n"),
            ("Antigravity", "Gemini 4 Neon (High)"),
        )
        self.assertEqual(
            parse_signature('<img src="gpt.svg" alt="GPT" /> **Codex · GPT-6.2 Sol**'),
            ("Codex", "GPT-6.2 Sol"),
        )
        self.assertEqual(parse_signature("**Codex - GPT-6.2 Sol**"), ("Codex", "GPT-6.2 Sol"))


if __name__ == "__main__":
    unittest.main()
