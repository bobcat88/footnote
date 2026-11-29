#!/usr/bin/env python3
"""Unit tests for scripts/backlog_rank.py."""

import tempfile
import unittest
from pathlib import Path

from backlog_rank import build_html_report, compute_scores, normalize_issue, parse_dependencies, pick_wave


def make_issue(
    number: int,
    title: str,
    labels: list[str],
    body: str = "",
) -> dict:
    return {
        "number": number,
        "title": title,
        "url": f"https://gitlab.com/example/repo/-/issues/{number}",
        "labels": [{"name": lbl} for lbl in labels],
        "body": body,
    }


class BacklogRankTests(unittest.TestCase):
    def test_dependency_parsing_ignores_non_dependency_refs(self) -> None:
        body = (
            "Follow-up to #677 and #712.\n"
            "Depends: #107, #200\n"
            "Blocked by #305\n"
            "Also Depends on #400\n"
        )
        self.assertEqual(parse_dependencies(body, self_number=500), [107, 200, 305, 400])

    def test_score_math_tie_breaking_and_unblock_bonus(self) -> None:
        issues = [
            make_issue(1, "E1 Epic", ["epic", "memory"]),
            # Unblocks two issues (#3, #4) -> x1.15; 4 * 4 * 0.85 * 1.15 = 15.64
            make_issue(2, "Unblocker", ["story", "library", "val:4", "spd:4", "conf:med"]),
            # Blocked by open #2 -> dep-blocked, even though 5*5 = 25
            make_issue(3, "Blocked A", ["story", "memory", "val:5", "spd:5", "conf:high"], "Depends: #2"),
            # Blocked by open #2 via inline clause
            make_issue(4, "Blocked B", ["story", "code", "val:5", "spd:4", "conf:high"], "Blocked by #2"),
            # Tie test: both score 16.00 (4*4*1.0 and 5*4? no, 4*4 vs 4*4? let's test 4*4 vs 5*4*0.85? -> 16 vs 12; test 4*3=12 vs 3*4=12)
            make_issue(5, "Higher val tie", ["story", "code", "val:4", "spd:3", "conf:high"]),
            make_issue(6, "Lower val tie", ["story", "hooks", "val:3", "spd:4", "conf:high"]),
            make_issue(7, "No labels yet", ["story", "memory"]),
        ]
        scored, epics = compute_scores(issues)
        self.assertEqual([e.number for e in epics], [1])
        by_num = {it.number: it for it in scored}

        self.assertEqual(by_num[2].unblocks, 2)
        self.assertEqual(by_num[2].unblock_mult, 1.15)
        self.assertEqual(by_num[2].score, 15.64)
        self.assertEqual(by_num[2].status, "runnable")

        self.assertEqual(by_num[3].status, "dep-blocked")
        self.assertEqual(by_num[3].open_deps, [2])
        self.assertEqual(by_num[4].status, "dep-blocked")

        # Tie between #5 (val=4, spd=3 -> 12.0) and #6 (val=3, spd=4 -> 12.0): #5 wins on higher val
        runnable_nums = [it.number for it in scored if it.status == "runnable"]
        self.assertEqual(runnable_nums, [2, 5, 6])
        self.assertEqual(by_num[7].status, "untriaged")

    def test_wave_picker_3_plus_1_and_area_disjointness(self) -> None:
        issues = [
            make_issue(10, "QW mem 1", ["story", "memory", "val:4", "spd:5", "conf:high"]),      # 20.0
            make_issue(11, "QW mem 2 (same area)", ["story", "memory", "val:4", "spd:4", "conf:high"]),  # 16.0
            make_issue(12, "QW hooks", ["story", "hooks", "val:4", "spd:4", "conf:high"]),       # 16.0
            make_issue(13, "QW code", ["story", "code", "val:4", "spd:4", "conf:med"]),          # 13.6
            make_issue(14, "Bet launcher", ["story", "launcher", "val:5", "spd:3", "conf:high"]), # 15.0 (spd<=3, val>=4)
            make_issue(15, "Manual item", ["story", "installer", "val:5", "spd:5", "conf:high", "lane:manual"]),
            make_issue(16, "Bench item", ["story", "bench", "val:3", "spd:5", "conf:high"]),     # 15.0
        ]
        scored, _ = compute_scores(issues)
        wave = pick_wave(scored, 4, "3+1")
        self.assertEqual(len(wave), 4)
        # First 3 Quick Wins pick disjoint non-bench areas (memory #10, hooks #12, bench #16 is bench-only so #13 doesn't collide; #11 skipped!)
        nums = [e["issue"].number for e in wave]
        slots = [e["slot"] for e in wave]
        self.assertEqual(slots, ["Quick Win", "Quick Win", "Quick Win", "Big Bet"])
        self.assertEqual(nums, [10, 12, 16, 14])

    def test_wave_picker_falls_back_when_no_big_bet_or_few_areas(self) -> None:
        issues = [
            make_issue(20, "A", ["story", "memory", "val:3", "spd:5", "conf:high"]),
            make_issue(21, "B", ["story", "memory", "val:3", "spd:4", "conf:high"]),
            make_issue(22, "C", ["story", "memory", "val:2", "spd:5", "conf:high"]),
            make_issue(23, "D", ["story", "memory", "val:2", "spd:4", "conf:high"]),
        ]
        scored, _ = compute_scores(issues)
        wave = pick_wave(scored, 4, "3+1")
        self.assertEqual([e["issue"].number for e in wave], [20, 21, 22, 23])

    def test_bugs_structurally_outrank_stories_and_win_wave_slots(self) -> None:
        issues = [
            make_issue(40, "Top perf story", ["story", "search", "val:5", "spd:5", "conf:high"]),   # 25.0
            make_issue(41, "Val4 bug QW", ["bug", "memory", "val:4", "spd:4", "conf:high"]),         # 16.0
            make_issue(42, "Val3 bug QW", ["bug", "hooks", "val:3", "spd:5", "conf:med"]),           # 12.75
            make_issue(43, "Big Bet perf story", ["story", "code", "val:5", "spd:3", "conf:high"]),  # 15.0
            make_issue(44, "Val4 bug Big Bet", ["bug", "installer", "val:4", "spd:2", "conf:med"]),  # 6.8
        ]
        scored, _ = compute_scores(issues)
        self.assertEqual([it.number for it in scored], [41, 42, 44, 40, 43])

        wave_3_plus_1 = pick_wave(scored, 4, "3+1")
        self.assertEqual([e["slot"] for e in wave_3_plus_1], ["Quick Win", "Quick Win", "Quick Win", "Big Bet"])
        self.assertEqual([e["issue"].number for e in wave_3_plus_1], [41, 42, 40, 44])

        # Also verify pure mode and unsorted direct pick_wave input put all bugs ahead of stories.
        wave_pure = pick_wave(list(reversed(scored)), 4, "pure")
        self.assertEqual([e["issue"].number for e in wave_pure], [41, 42, 44, 40])

    def test_html_report_is_self_contained(self) -> None:
        issues = [
            make_issue(30, "Ship matrix", ["story", "engineering", "val:5", "spd:4", "conf:high"]),
            make_issue(31, "Cross-encoder", ["story", "search", "val:5", "spd:3", "conf:med"]),
        ]
        scored, _ = compute_scores(issues)
        wave = pick_wave(scored, 4, "3+1")
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "matrix.html"
            out.write_text(build_html_report("example/repo", scored, wave), encoding="utf-8")
            text = out.read_text(encoding="utf-8")
            self.assertIn("<svg id=\"mx\"", text)
            self.assertIn("Ship matrix", text)
            self.assertIn('"number": 31', text)
            self.assertNotIn("https://cdn", text)


class NormalizeIssueTests(unittest.TestCase):
    def test_gitlab_issue_becomes_story(self) -> None:
        row = {"iid": 12, "title": "T", "labels": ["val:4", "spd:5"], "description": "Depends on: #3",
               "web_url": "https://gitlab.com/g/p/-/issues/12"}
        scored, _ = compute_scores([normalize_issue(row)])
        self.assertEqual(scored[0].number, 12)
        self.assertEqual(scored[0].deps, [3])
        self.assertEqual(scored[0].url, row["web_url"])
        self.assertEqual(scored[0].status, "runnable")


if __name__ == "__main__":
    unittest.main()
