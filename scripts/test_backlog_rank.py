#!/usr/bin/env python3
"""Unit tests for scripts/backlog_rank.py."""

import io
import json
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path

from backlog_rank import (
    build_html_report,
    compute_scores,
    load_tier_labels,
    main as backlog_main,
    normalize_issue,
    parse_dependencies,
    pick_wave,
    propose_tier,
    tier_agreement,
)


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


class TierProposalTests(unittest.TestCase):
    def test_floor_forces_reasoning_despite_mechanical_cues(self) -> None:
        issues = [
            make_issue(
                101,
                "Fix typo in authentication secret handling",
                ["story", "security", "val:3", "spd:5", "conf:high", "agent:claude"],
            )
        ]
        scored, _ = compute_scores(issues)
        prop = propose_tier(scored[0])
        self.assertEqual(prop.tier, "reasoning")
        self.assertTrue(prop.floor)
        self.assertEqual(prop.provider, "anthropic")
        self.assertEqual(prop.model, "claude-opus-5-5")

    def test_mechanical_executor_reasoning_classification(self) -> None:
        issues = [
            make_issue(201, "Fix typo in README", ["story", "docs", "val:2", "spd:5", "conf:high", "agent:claude"]),
            make_issue(202, "Add --tiers flag", ["story", "engineering", "val:3", "spd:4", "conf:med", "agent:gemini"]),
            make_issue(203, "Investigate flaky test", ["story", "search", "val:4", "spd:2", "conf:low", "agent:gpt"]),
            make_issue(204, "Research new index", ["story", "search", "val:4", "spd:3", "conf:med", "lane:research"]),
        ]
        scored, _ = compute_scores(issues)
        by_num = {it.number: propose_tier(it) for it in scored}

        self.assertEqual(by_num[201].tier, "mechanical")
        self.assertEqual(by_num[201].model, "claude-haiku-5-5")

        self.assertEqual(by_num[202].tier, "executor")
        self.assertEqual(by_num[202].provider, "google")
        self.assertEqual(by_num[202].model, "gemini-4-hydrogen (low)")

        self.assertEqual(by_num[203].tier, "reasoning")
        self.assertEqual(by_num[203].provider, "openai")

        self.assertEqual(by_num[204].tier, "reasoning")
        self.assertEqual(by_num[204].model, "claude-opus-5-5")

    def test_cli_tiers_and_pick_outputs(self) -> None:
        issues = [
            make_issue(301, "Fix typo in docs", ["story", "docs", "val:4", "spd:5", "conf:high", "agent:claude"]),
            make_issue(302, "Add wave routing", ["story", "engineering", "val:4", "spd:4", "conf:med", "agent:gemini"]),
            make_issue(303, "Audit auth token", ["story", "hooks", "val:5", "spd:3", "conf:high", "agent:claude"]),
            make_issue(304, "Refactor search", ["story", "search", "val:4", "spd:4", "conf:high"]),
        ]
        with tempfile.TemporaryDirectory() as tmp:
            snap = Path(tmp) / "issues.json"
            snap.write_text(json.dumps(issues), encoding="utf-8")

            for argv in (
                ["backlog_rank.py", "--input", str(snap), "--tiers"],
                ["backlog_rank.py", "--input", str(snap), "--tiers", "--format", "json"],
                ["backlog_rank.py", "--input", str(snap), "--pick", "4", "--mix", "3+1"],
                ["backlog_rank.py", "--input", str(snap), "--pick", "4", "--mix", "3+1", "--format", "json"],
            ):
                buf = io.StringIO()
                old_argv = sys.argv
                try:
                    sys.argv = argv
                    with redirect_stdout(buf):
                        rc = backlog_main()
                finally:
                    sys.argv = old_argv
                self.assertEqual(rc, 0)
                out = buf.getvalue()
                if "json" in argv:
                    data = json.loads(out)
                    self.assertTrue(all("tier" in row and "proposed_model" in row for row in data))
                elif "--tiers" in argv:
                    self.assertIn("Provider / Model", out)
                    self.assertIn("claude-opus-5-5", out)
                else:
                    self.assertIn("Tier", out)
                    self.assertIn("Model", out)

    def test_wave5_calibration_regressions(self) -> None:
        # 1) Docs issue warning about Windows credentials in body -> mechanical (floor=False)
        docs_cred = make_issue(
            401,
            "docs(wsl): run Claude Code natively inside WSL",
            ["story", "docs", "val:4", "spd:4", "conf:high"],
            body="## Problem\nWindows credentials are not shared with WSL.\n",
        )
        # 2) Standard 2,500-char feature story mentioning review in footer/DoD -> executor (floor=False)
        long_footer_body = (
            "## Problem\nAdd a standard feature flag.\n"
            + ("Detail line with enough context for a standard feature story.\n" * 40)
            + "\n---\n_Peer review: checked_\nDefinition of done: code review passed.\n"
        )
        feat_story = make_issue(
            402,
            "feat(cli): add output mode flag",
            ["story", "engineering", "val:4", "spd:4", "conf:high"],
            body=long_footer_body,
        )
        # 3) Prose mentioning "open questions" vs explicit ## Open questions section with '?'
        prose_oq = make_issue(
            403,
            "feat(routing): tune tier weights",
            ["story", "engineering", "val:4", "spd:4", "conf:med"],
            body="## Problem\nNote that open questions are strong difficulty cues in prose.\n",
        )
        real_oq = make_issue(
            404,
            "feat(routing): tune tier weights",
            ["story", "engineering", "val:4", "spd:4", "conf:med"],
            body="## Open questions\n- Which model should be the default?\n",
        )
        # 4) DoD "security review" in Acceptance criteria vs encryption label / Independent security review title
        dod_sec = make_issue(
            405,
            "test(launcher): add component tests",
            ["story", "launcher", "val:4", "spd:3", "conf:high"],
            body="## Problem\nRender React screens.\n## Acceptance criteria\n- Pass security review\n",
        )
        enc_lbl = make_issue(
            406,
            "feat(store): add key helper",
            ["story", "encryption", "val:4", "spd:4", "conf:high"],
        )
        indep_sec = make_issue(
            407,
            "Independent security review",
            ["story", "val:4", "spd:4", "conf:high"],
        )
        # 5) research(skills): audit ... (floor=False), ci long-lived token (floor=True), refactor(hooks): split ... (floor=False)
        res_audit = make_issue(
            408,
            "research(skills): audit Baseline web guidance",
            ["story", "engineering", "val:4", "spd:4", "conf:med"],
        )
        ci_token = make_issue(
            409,
            "ci: publish the wiki without a long-lived token",
            ["story", "engineering", "val:4", "spd:3", "conf:med"],
        )
        ref_split = make_issue(
            410,
            "refactor(hooks): split src/hook.rs into per-event modules",
            ["story", "hooks", "val:4", "spd:3", "conf:high"],
        )

        scored, _ = compute_scores([
            docs_cred, feat_story, prose_oq, real_oq,
            dod_sec, enc_lbl, indep_sec, res_audit, ci_token, ref_split,
        ])
        by_num = {it.number: propose_tier(it) for it in scored}

        self.assertEqual((by_num[401].tier, by_num[401].floor), ("mechanical", False))
        self.assertEqual((by_num[402].tier, by_num[402].floor), ("executor", False))
        self.assertEqual((by_num[403].tier, by_num[403].floor), ("executor", False))
        self.assertEqual((by_num[404].tier, by_num[404].floor), ("reasoning", False))
        self.assertEqual(by_num[404].reason, "open questions")
        self.assertEqual((by_num[405].tier, by_num[405].floor), ("executor", False))
        self.assertEqual((by_num[406].tier, by_num[406].floor), ("reasoning", True))
        self.assertEqual((by_num[407].tier, by_num[407].floor), ("reasoning", True))
        self.assertEqual((by_num[408].tier, by_num[408].floor), ("reasoning", False))
        self.assertEqual((by_num[409].tier, by_num[409].floor), ("reasoning", True))
        self.assertEqual((by_num[410].tier, by_num[410].floor), ("reasoning", False))

    def test_seats_move_unseated_provider_to_first_seat(self) -> None:
        scored, _ = compute_scores([
            make_issue(501, "Add wave routing", ["story", "engineering", "val:4", "spd:4", "conf:med", "agent:gemini"]),
        ])
        it = scored[0]
        self.assertEqual(propose_tier(it).provider, "google")
        seated = propose_tier(it, seats=("anthropic", "openai"))
        self.assertEqual((seated.provider, seated.model), ("anthropic", "claude-sonnet-5-5"))
        self.assertEqual(propose_tier(it, seats=("google",)).provider, "google")
        wave = pick_wave(scored, 1, "pure", seats=("anthropic",))
        self.assertEqual(wave[0]["proposed_provider"], "anthropic")

    def test_owner_labels_load_and_agreement(self) -> None:
        scored, _ = compute_scores([
            make_issue(601, "Fix typo in README", ["story", "docs", "val:2", "spd:5", "conf:high"]),
            make_issue(602, "Add wave routing", ["story", "engineering", "val:4", "spd:4", "conf:med"]),
            make_issue(603, "Untouched", ["story", "engineering", "val:3", "spd:3", "conf:med"]),
        ])
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "labels.json"
            path.write_text(
                json.dumps({"labels": {"601": {"tier": "mechanical"}, "602": {"tier": "reasoning"}, "9": {"tier": "bogus"}}}),
                encoding="utf-8",
            )
            labels = load_tier_labels(path)
            self.assertEqual(labels, {601: "mechanical", 602: "reasoning"})
            self.assertEqual(tier_agreement(scored, labels), (1, 2))
            self.assertEqual(load_tier_labels(Path(tmp) / "missing.json"), {})
            snap = Path(tmp) / "issues.json"
            snap.write_text(json.dumps([make_issue(601, "Fix typo in README", ["story", "docs", "val:2", "spd:5", "conf:high"])]), encoding="utf-8")
            buf = io.StringIO()
            old_argv = sys.argv
            try:
                sys.argv = ["backlog_rank.py", "--input", str(snap), "--tiers", "--labels", str(path)]
                with redirect_stdout(buf):
                    self.assertEqual(backlog_main(), 0)
            finally:
                sys.argv = old_argv
            self.assertIn("Owner-reviewed: 1 of 1; proposal agrees on 1 (100%).", buf.getvalue())


if __name__ == "__main__":
    unittest.main()
