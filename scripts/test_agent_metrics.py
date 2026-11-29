#!/usr/bin/env python3
"""Unit tests for scripts/agent_metrics.py (no network)."""

import unittest

from agent_metrics import analyze, normalize_item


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


if __name__ == "__main__":
    unittest.main()
