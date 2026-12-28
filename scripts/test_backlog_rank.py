#!/usr/bin/env python3
"""Unit tests for scripts/backlog_rank.py."""

import io
import json
import os
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from datetime import datetime, timezone
from pathlib import Path
from unittest import mock

if str(Path(__file__).resolve().parent) not in sys.path:
    sys.path.insert(0, str(Path(__file__).resolve().parent))

from backlog_rank import (
    CODE_IMPACT_TIMEOUT_S,
    DECISION_FIELDS,
    MAX_IMPACT_SYMBOLS,
    MAX_LINE_BYTES,
    OUTCOME_FIELDS,
    append_routing_records,
    blast_radii,
    build_html_report,
    classify_merged,
    code_impact_radius,
    compute_scores,
    extract_named_refs,
    fetch_merged_mrs,
    fetch_open_issues,
    load_blast_radius_json,
    load_tier_labels,
    main as backlog_main,
    normalize_issue,
    normalize_mr,
    parse_dependencies,
    pick_wave,
    propose_tier,
    resolve_outcome,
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

    def test_non_product_area_labels_get_own_buckets(self) -> None:
        issues = [
            make_issue(50, "Skills issue", ["story", "skills", "val:3", "spd:4", "conf:high"]),
            make_issue(51, "Security issue", ["story", "security", "val:4", "spd:4", "conf:high"]),
            make_issue(52, "Docs issue", ["story", "docs", "val:2", "spd:5", "conf:high"]),
            make_issue(53, "Product + security", ["story", "memory", "security", "val:4", "spd:4", "conf:high"]),
        ]
        scored, _ = compute_scores(issues)
        by_num = {it.number: it for it in scored}
        self.assertEqual(by_num[50].area, "skills")
        self.assertEqual(by_num[51].area, "security")
        self.assertEqual(by_num[52].area, "docs")
        self.assertEqual(by_num[53].area, "memory")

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
    def test_fetch_all_pages_and_surface_final_issues(self) -> None:
        from gitlab_api import GitLab

        rows = [{"iid": i, "title": f"Issue {i}", "labels": ["story", "val:1", "spd:1"]}
                for i in range(1, 306)]
        rows[303]["labels"] = ["story"]
        rows[304]["labels"] = ["bug", "val:5", "spd:5", "conf:high"]

        def responses():
            for page in range(4):
                response = mock.MagicMock()
                response.__enter__.return_value = response
                response.read.return_value = json.dumps(rows[page * 100:(page + 1) * 100]).encode()
                response.headers = {"x-next-page": str(page + 2) if page < 3 else ""}
                yield response

        client = GitLab(lazy_token=False)
        with mock.patch.object(client, "_open", side_effect=responses()):
            fetched = fetch_open_issues("example/repo", client)
        self.assertEqual(len(fetched), 305)
        with mock.patch.object(client, "_open", side_effect=responses()):
            self.assertEqual(len(fetch_open_issues("example/repo", client, limit=120)), 120)
        for flag, expected in (("--untriaged", 304), ("--all", 305)):
            output = io.StringIO()
            with (mock.patch("backlog_rank.GitLab", return_value=client),
                  mock.patch.object(client, "_open", side_effect=responses()),
                  mock.patch.object(sys, "argv", ["backlog_rank", "--project", "example/repo", flag, "--format", "json"]),
                  redirect_stdout(output)):
                self.assertEqual(backlog_main(), 0)
            result = json.loads(output.getvalue())
            self.assertIn(expected, [issue["number"] for issue in result])
            if flag == "--all":
                self.assertEqual(result[0]["number"], 305)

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
        self.assertEqual(by_num[202].model, "gemini-helium (low)")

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


def _run_cli(argv: list[str]) -> tuple[int, str, str]:
    out_buf = io.StringIO()
    err_buf = io.StringIO()
    old_argv = sys.argv
    try:
        sys.argv = argv
        with redirect_stdout(out_buf), redirect_stderr(err_buf):
            rc = backlog_main()
    finally:
        sys.argv = old_argv
    return rc, out_buf.getvalue(), err_buf.getvalue()


class BlastRadiusTests(unittest.TestCase):
    def test_blast_radius_escalation_mirrors_263(self) -> None:
        scored, _ = compute_scores([
            make_issue(701, "Fix typo in README", ["story", "docs", "val:2", "spd:5", "conf:high", "agent:claude"]),
        ])
        it = scored[0]

        p_none = propose_tier(it)
        self.assertEqual((p_none.tier, p_none.floor, p_none.blast_radius), ("mechanical", False, None))

        p_low = propose_tier(it, blast_radius=4)
        self.assertEqual((p_low.tier, p_low.floor, p_low.blast_radius), ("mechanical", False, 4))

        p_exec_lo = propose_tier(it, blast_radius=5)
        self.assertEqual((p_exec_lo.tier, p_exec_lo.floor), ("executor", False))
        self.assertEqual(p_exec_lo.reason, "moderate blast radius (5 >= 5)")
        self.assertIn("blast_radius_executor:5", p_exec_lo.signals)

        p_exec_hi = propose_tier(it, blast_radius=14)
        self.assertEqual((p_exec_hi.tier, p_exec_hi.floor), ("executor", False))
        self.assertEqual(p_exec_hi.reason, "moderate blast radius (14 >= 5)")
        self.assertIn("blast_radius_executor:14", p_exec_hi.signals)

        p_reas = propose_tier(it, blast_radius=15)
        self.assertEqual((p_reas.tier, p_reas.floor, p_reas.blast_radius), ("reasoning", False, 15))
        self.assertEqual(p_reas.reason, "high blast radius (15 >= 15)")
        self.assertIn("blast_radius_reasoning:15", p_reas.signals)
        self.assertEqual(p_reas.model, "claude-opus-5-5")

    def test_floor_beats_blast_radius(self) -> None:
        scored, _ = compute_scores([
            make_issue(
                702,
                "Rotate authentication secret key",
                ["story", "security", "val:5", "spd:5", "conf:high", "agent:claude"],
            ),
        ])
        it = scored[0]
        prop = propose_tier(it, blast_radius=25)
        self.assertEqual(prop.tier, "reasoning")
        self.assertTrue(prop.floor)
        self.assertEqual(prop.blast_radius, 25)
        self.assertTrue(prop.reason.startswith("guardrail floor:"))
        self.assertIn("guardrail_floor:security", prop.signals)

    def test_extract_named_refs_counts_only_code_refs(self) -> None:
        body = (
            "## Problem\n"
            "Update `crates/core/src/routing.rs`, `backlog_rank.py`, and `.gitlab-ci.yml`.\n"
            "Duplicate `backlog_rank.py` is ignored.\n"
            "Inspect `resolve_outcome()`, `crate::routing::DecisionRecord`, `TierProposal`, "
            "`propose_tier`, and duplicate `resolve_outcome`.\n"
            "Ignore `val`, `spd:4`, `--tiers`, `cargo test`, `plain`, `JSON`, and `https://gitlab.com/a/b`.\n"
            "## Verification\n"
            "Run `ignored/verif.rs` and `ignored_fn()`.\n"
            "---\n"
            "Footer `ignored/footer.py`.\n"
        )
        paths, symbols = extract_named_refs(body)
        self.assertEqual(paths, ["crates/core/src/routing.rs", "backlog_rank.py", ".gitlab-ci.yml"])
        self.assertEqual(symbols, ["resolve_outcome", "DecisionRecord", "TierProposal", "propose_tier"])

    def test_named_paths_thresholds(self) -> None:
        def issue_with_n_paths(n: int) -> dict:
            refs = ", ".join(f"`src/file_{i}.rs`" for i in range(n))
            return make_issue(
                710 + n,
                "Fix typo in docs",
                ["story", "docs", "val:2", "spd:5", "conf:high", "agent:claude"],
                body=f"## Problem\nTouch {refs}.\n",
            )

        scored, _ = compute_scores([issue_with_n_paths(1), issue_with_n_paths(2), issue_with_n_paths(5), issue_with_n_paths(6)])
        by_num = {it.number: it for it in scored}

        p1 = propose_tier(by_num[711])
        self.assertEqual((p1.tier, p1.named_paths), ("mechanical", 1))

        p2 = propose_tier(by_num[712])
        self.assertEqual((p2.tier, p2.floor, p2.named_paths), ("executor", False, 2))
        self.assertEqual(p2.reason, "multiple named paths (2 >= 2)")
        self.assertIn("named_paths_executor:2", p2.signals)

        p5 = propose_tier(by_num[715])
        self.assertEqual((p5.tier, p5.named_paths), ("executor", 5))

        p6 = propose_tier(by_num[716])
        self.assertEqual((p6.tier, p6.floor, p6.named_paths), ("reasoning", False, 6))
        self.assertEqual(p6.reason, "many named paths (6 >= 6)")
        self.assertIn("named_paths_reasoning:6", p6.signals)

        # Priority: blast radius wins reason over named paths at same tier, while both signals are recorded.
        p_both = propose_tier(by_num[716], blast_radius=15)
        self.assertEqual(p_both.tier, "reasoning")
        self.assertEqual(p_both.reason, "high blast radius (15 >= 15)")
        self.assertIn("blast_radius_reasoning:15", p_both.signals)
        self.assertIn("named_paths_reasoning:6", p_both.signals)

        # Cross-tier: named_paths >= 6 (reasoning) outranks blast_radius=6 (executor).
        p_cross = propose_tier(by_num[716], blast_radius=6)
        self.assertEqual(p_cross.tier, "reasoning")
        self.assertEqual(p_cross.reason, "many named paths (6 >= 6)")
        self.assertIn("blast_radius_executor:6", p_cross.signals)
        self.assertIn("named_paths_reasoning:6", p_cross.signals)

    def test_code_impact_radius_noop_and_union(self) -> None:
        calls: list[tuple[list[str], dict]] = []

        def fake_runner(cmd, **kwargs):
            calls.append((cmd, kwargs))
            sym = cmd[2]
            if sym == "sym_a":
                payload = {"found": [{"kind": "fn", "path": "src\\a.rs"}], "files": ["src/b.rs", "src\\c.rs"]}
                return subprocess.CompletedProcess(cmd, 0, stdout=json.dumps(payload), stderr="")
            if sym == "sym_b":
                payload = {"found": [{"kind": "fn", "path": "src/a.rs"}], "files": ["src/c.rs", "src/d.rs"]}
                return subprocess.CompletedProcess(cmd, 0, stdout=json.dumps(payload), stderr="")
            if sym == "sym_timeout":
                raise subprocess.TimeoutExpired(cmd, CODE_IMPACT_TIMEOUT_S)
            if sym == "sym_badjson":
                return subprocess.CompletedProcess(cmd, 0, stdout="{not json", stderr="")
            if sym == "sym_fail":
                return subprocess.CompletedProcess(cmd, 1, stdout="", stderr="boom")
            return subprocess.CompletedProcess(cmd, 0, stdout=json.dumps({"found": [], "files": []}), stderr="")

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self.assertIsNone(code_impact_radius(["sym_a"], root, None, runner=fake_runner))
            self.assertIsNone(code_impact_radius([], root, "footnote", runner=fake_runner))
            self.assertEqual(calls, [])

            syms = ["sym_a", "sym_b", "sym_timeout", "sym_badjson", "sym_fail", "sym_empty", "s7", "s8", "s9_ignored"]
            radius = code_impact_radius(syms, root, "footnote", runner=fake_runner)
            self.assertEqual(radius, 4)  # src/a.rs, src/b.rs, src/c.rs, src/d.rs
            self.assertEqual(len(calls), MAX_IMPACT_SYMBOLS)
            self.assertEqual(calls[0][1]["timeout"], CODE_IMPACT_TIMEOUT_S)
            self.assertEqual(calls[0][1]["env"]["FOOTNOTE_CODE_AUTOSYNC"], "0")
            self.assertNotIn("shell", calls[0][1])

            self.assertIsNone(code_impact_radius(["sym_empty", "sym_fail"], root, "footnote", runner=fake_runner))

            # Missing binary prints one stderr note and returns empty dict.
            scored, _ = compute_scores([
                make_issue(720, "Update helper", ["story", "val:3", "spd:4"], body="Touch `sym_a()`."),
            ])
            err_buf = io.StringIO()
            with mock.patch("backlog_rank.shutil.which", return_value=None), redirect_stderr(err_buf):
                got = blast_radii(scored, code_root=root, footnote_bin=None)
            self.assertEqual(got, {})
            self.assertIn("note: footnote binary not found; blast radius skipped", err_buf.getvalue())

    def test_cli_blast_radius_json(self) -> None:
        issues = [
            make_issue(731, "Fix typo in README", ["story", "docs", "val:3", "spd:5", "conf:high", "agent:claude"]),
            make_issue(732, "Fix typo in guide", ["story", "docs", "val:3", "spd:5", "conf:high", "agent:claude"]),
        ]
        with tempfile.TemporaryDirectory() as tmp:
            snap = Path(tmp) / "issues.json"
            snap.write_text(json.dumps(issues), encoding="utf-8")
            blast_path = Path(tmp) / "blast.json"
            blast_path.write_text(json.dumps({"731": 16, "732": None}), encoding="utf-8")

            rc, out, _ = _run_cli(["backlog_rank.py", "--input", str(snap), "--tiers", "--blast-radius-json", str(blast_path)])
            self.assertEqual(rc, 0)
            self.assertIn("Blast", out)
            self.assertIn("16", out)

            rc, out, _ = _run_cli(
                ["backlog_rank.py", "--input", str(snap), "--tiers", "--blast-radius-json", str(blast_path), "--format", "json"]
            )
            self.assertEqual(rc, 0)
            rows = {r["number"]: r for r in json.loads(out)}
            self.assertEqual(rows[731]["tier"], "reasoning")
            self.assertEqual(rows[731]["blast_radius"], 16)
            self.assertIn("blast_radius_reasoning:16", rows[731]["tier_signals"])
            self.assertEqual(rows[732]["tier"], "mechanical")
            self.assertIsNone(rows[732]["blast_radius"])

            # Invalid JSON inputs fail with SystemExit.
            for bad_content in ("[]", '{"abc": 5}', '{"731": true}', '{"731": -1}', '{"731": "10"}', "{bad"):
                bad_path = Path(tmp) / "bad.json"
                bad_path.write_text(bad_content, encoding="utf-8")
                with self.assertRaises(SystemExit) as ctx:
                    load_blast_radius_json(bad_path)
                self.assertIn("--blast-radius-json", str(ctx.exception))

    def test_pick_wave_carries_blast_and_model(self) -> None:
        issues = [
            make_issue(741, "Fix typo in README", ["story", "docs", "val:4", "spd:5", "conf:high", "agent:claude"]),
        ]
        scored, _ = compute_scores(issues)
        wave = pick_wave(scored, 1, "pure", blast={741: 20})
        self.assertEqual(wave[0]["tier"], "reasoning")
        self.assertEqual(wave[0]["blast_radius"], 20)
        self.assertEqual(wave[0]["named_paths"], 0)
        self.assertIn("blast_radius_reasoning:20", wave[0]["tier_signals"])
        self.assertEqual(wave[0]["proposed_model"], "claude-opus-5-5")

        with tempfile.TemporaryDirectory() as tmp:
            snap = Path(tmp) / "issues.json"
            snap.write_text(json.dumps(issues), encoding="utf-8")
            blast_path = Path(tmp) / "blast.json"
            blast_path.write_text(json.dumps({"741": 20}), encoding="utf-8")
            rc, out, _ = _run_cli(
                ["backlog_rank.py", "--input", str(snap), "--pick", "1", "--blast-radius-json", str(blast_path), "--format", "json"]
            )
            self.assertEqual(rc, 0)
            rows = json.loads(out)
            self.assertEqual(rows[0]["blast_radius"], 20)
            self.assertEqual(rows[0]["proposed_model"], "claude-opus-5-5")
            self.assertIn("blast_radius_reasoning:20", rows[0]["tier_signals"])


def _make_mr(
    iid: int,
    title: str,
    merged_at: str,
    *,
    updated_at: str | None = None,
    state: str = "merged",
    description: str = "",
    labels: list[str] | None = None,
    source_branch: str = "",
    merge_commit_sha: str | None = None,
) -> dict:
    return {
        "iid": iid,
        "title": title,
        "state": state,
        "merged_at": merged_at,
        "updated_at": updated_at or merged_at,
        "description": description,
        "labels": labels or [],
        "source_branch": source_branch,
        "merge_commit_sha": merge_commit_sha,
        "web_url": f"https://gitlab.com/example/repo/-/merge_requests/{iid}",
    }


class MergedOutcomeTests(unittest.TestCase):
    def test_resolve_outcome_mirrors_rust(self) -> None:
        self.assertEqual(
            resolve_outcome(tests_passed=True, build_passed=False, user_reprompted=True, escalated=True),
            {"resolved": True, "signal": "tests_green", "confidence": "high", "low_confidence": False},
        )
        self.assertEqual(
            resolve_outcome(tests_passed=False, build_passed=True),
            {"resolved": False, "signal": "tests_failed", "confidence": "high", "low_confidence": False},
        )
        self.assertEqual(
            resolve_outcome(tests_passed=None, build_passed=True, escalated=True),
            {"resolved": True, "signal": "build_green", "confidence": "high", "low_confidence": False},
        )
        self.assertEqual(
            resolve_outcome(tests_passed=None, build_passed=False),
            {"resolved": False, "signal": "build_failed", "confidence": "high", "low_confidence": False},
        )
        self.assertEqual(
            resolve_outcome(user_reprompted=False, escalated=True),
            {"resolved": False, "signal": "escalated", "confidence": "low", "low_confidence": True},
        )
        self.assertEqual(
            resolve_outcome(user_reprompted=True, escalated=False),
            {"resolved": False, "signal": "reprompted", "confidence": "low", "low_confidence": True},
        )
        self.assertEqual(
            resolve_outcome(user_reprompted=False, escalated=False),
            {"resolved": True, "signal": "no_reprompt", "confidence": "low", "low_confidence": True},
        )
        self.assertEqual(
            resolve_outcome(None, None, None, False),
            {"resolved": True, "signal": "no_escalation", "confidence": "low", "low_confidence": True},
        )

    def test_record_merged_dry_run(self) -> None:
        secret_phrase = "CONFIDENTIAL_RAW_TITLE_TOKEN"
        mrs = [
            _make_mr(
                10,
                f"feat(routing): ship {secret_phrase}",
                "2026-10-01T10:00:00Z",
                description="Closes #101\nPart of #99\n\n**Claude Code · claude-sonnet-5-5**\n",
                labels=["agent:claude", "val:4", "spd:4", "conf:med"],
                source_branch="feat/101-ship",
                merge_commit_sha="deadbeef1234567890",
            ),
            _make_mr(
                11,
                "feat(code): add index flag",
                "2026-10-02T10:00:00Z",
                description="Fixes #102\n\n**Antigravity · Gemini 4 Neon (High)**\n",
                labels=["agent:gemini"],
                merge_commit_sha="cafebabe1234567890",
            ),
            _make_mr(
                12,
                'Revert "feat(code): add index flag"',
                "2026-10-05T10:00:00Z",
                description="This reverts commit cafebabe.",
            ),
            _make_mr(
                13,
                "feat(search): tune scorer",
                "2026-10-03T10:00:00Z",
                description="Closes #103\n",
            ),
            _make_mr(
                14,
                "fix(search): correct edge case",
                "2026-10-10T10:00:00Z",
                description="Relates to #103\n",
            ),
            _make_mr(
                15,
                "feat(docs): recent pending change",
                "2026-10-28T10:00:00Z",
            ),
            _make_mr(
                16,
                "feat(wip): not merged yet",
                "2026-10-01T10:00:00Z",
                state="opened",
            ),
        ]
        # Verify Part of #99 is excluded from issue links.
        norm10 = normalize_mr(mrs[0])
        self.assertIsNotNone(norm10)
        assert norm10 is not None
        self.assertEqual(norm10["issues"], [101])

        with tempfile.TemporaryDirectory() as tmp:
            mrs_path = Path(tmp) / "mrs.json"
            mrs_path.write_text(json.dumps({"merge_requests": mrs}), encoding="utf-8")
            log_path = Path(tmp) / "routing.jsonl"

            rc, out, err = _run_cli([
                "backlog_rank.py",
                "--record-merged",
                "--mrs-input",
                str(mrs_path),
                "--routing-log",
                str(log_path),
                "--dry-run",
                "--project",
                "johanproust/footnote",
                "--now",
                "2026-11-01T00:00:00Z",
            ])
            self.assertEqual(rc, 0)
            self.assertFalse(log_path.exists())
            self.assertNotIn(secret_phrase, out)
            self.assertNotIn(secret_phrase, err)

            recs = [json.loads(line) for line in out.splitlines() if line.strip()]
            # Judged MRs: !10 (resolved), !11 (reworked via revert), !13 (reworked via fix !14), !14 (resolved).
            self.assertEqual(len(recs), 8)
            decisions = [r for r in recs if r["kind"] == "decision"]
            outcomes = [r for r in recs if r["kind"] == "outcome"]
            self.assertEqual(len(decisions), 4)
            self.assertEqual(len(outcomes), 4)
            for dec in decisions:
                self.assertEqual(tuple(dec.keys()), DECISION_FIELDS)
                self.assertEqual(dec["client"], "backlog_rank")
                self.assertTrue(dec["shadow"])
            for oc in outcomes:
                self.assertEqual(tuple(oc.keys()), OUTCOME_FIELDS)
                self.assertEqual(oc["cost_source"], "billed")
                self.assertEqual(oc["billed"], {})
                self.assertTrue(oc["low_confidence"])
                self.assertEqual(oc["confidence"], "low")

            by_mr = {int(o["decision_id"].rsplit("-", 1)[1]): o for o in outcomes}
            self.assertEqual((by_mr[10]["resolved"], by_mr[10]["signal"], by_mr[10]["model_used"]), (True, "no_reprompt", "claude-sonnet-5-5"))
            self.assertEqual((by_mr[11]["resolved"], by_mr[11]["signal"]), (False, "reprompted"))
            self.assertEqual((by_mr[13]["resolved"], by_mr[13]["signal"]), (False, "reprompted"))
            self.assertEqual((by_mr[14]["resolved"], by_mr[14]["signal"]), (True, "no_reprompt"))
            self.assertIn("recorded 4, already 0, pending 1, reworked 2, unjudged 0, skipped 2", err)

    def test_record_merged_appends_and_dedups(self) -> None:
        mrs = [
            _make_mr(20, "feat(core): first change", "2026-10-01T00:00:00Z"),
            _make_mr(21, "feat(core): second change", "2026-10-02T00:00:00Z"),
        ]
        with tempfile.TemporaryDirectory() as tmp:
            mrs_path = Path(tmp) / "mrs.json"
            mrs_path.write_text(json.dumps(mrs), encoding="utf-8")
            log_path = Path(tmp) / "routing.jsonl"

            # First dry-run to capture the deterministic decision_id for !20.
            _, dry_out, _ = _run_cli([
                "backlog_rank.py", "--record-merged", "--mrs-input", str(mrs_path),
                "--dry-run", "--project", "g/p", "--now", "2026-11-01T00:00:00Z",
            ])
            first_dec = json.loads(dry_out.splitlines()[0])
            dec20_line = json.dumps(first_dec, separators=(",", ":")).encode("utf-8")

            # Seed log with bad UTF-8, garbage JSON, JSON array, >4 MiB line, and decision-only without trailing newline.
            oversized = b'{"kind":"decision","decision_id":"huge","pad":"' + (b"x" * (MAX_LINE_BYTES + 100)) + b'"}\n'
            with open(log_path, "wb") as fh:
                fh.write(b"\xff\xfe bad utf8\n")
                fh.write(b"{not valid json\n")
                fh.write(b"[]\n")
                fh.write(oversized)
                fh.write(dec20_line)  # intentionally missing trailing \n

            rc, out, _ = _run_cli([
                "backlog_rank.py", "--record-merged", "--mrs-input", str(mrs_path),
                "--routing-log", str(log_path), "--project", "g/p", "--now", "2026-11-01T00:00:00Z",
            ])
            self.assertEqual(rc, 0)
            self.assertIn("recorded 2, already 0", out)

            # Parse valid JSON dict lines written after the oversized/garbage prefix.
            valid_recs = []
            with open(log_path, "rb") as fh:
                for raw in fh:
                    if len(raw) > MAX_LINE_BYTES:
                        continue
                    try:
                        obj = json.loads(raw.decode("utf-8"))
                    except (UnicodeDecodeError, json.JSONDecodeError):
                        continue
                    if isinstance(obj, dict):
                        valid_recs.append(obj)
            # !20 had decision seeded -> only outcome appended (so 1 dec + 1 out). !21 -> 1 dec + 1 out. Total 4!
            self.assertEqual(len(valid_recs), 4)
            self.assertEqual(sum(1 for r in valid_recs if r["decision_id"] == first_dec["decision_id"] and r["kind"] == "decision"), 1)
            self.assertEqual(sum(1 for r in valid_recs if r["decision_id"] == first_dec["decision_id"] and r["kind"] == "outcome"), 1)

            # Second run is a complete no-op (all already recorded).
            rc2, out2, _ = _run_cli([
                "backlog_rank.py", "--record-merged", "--mrs-input", str(mrs_path),
                "--routing-log", str(log_path), "--project", "g/p", "--now", "2026-11-01T00:00:00Z",
            ])
            self.assertEqual(rc2, 0)
            self.assertIn("recorded 0, already 2", out2)

    def test_rotation_and_backup_dedup(self) -> None:
        def make_pair(did: str) -> tuple[dict, dict]:
            dec = {
                "kind": "decision", "decision_id": did, "ts_ms": 1, "session": None, "client": "backlog_rank",
                "task_sha256": "0" * 64, "task_len": 10, "provider": "anthropic", "provider_source": None,
                "tier": "executor", "floor": False, "advisory": False, "chosen_model": "m1", "used_model": None,
                "seat": "anthropic", "reason": "backlog_rank retro shadow: standard", "shadow": True,
            }
            out = {
                "kind": "outcome", "decision_id": did, "ts_ms": 1, "model_used": None, "task_class": "executor",
                "turns": 1, "retries": 0, "escalations": 0, "escalated_to": None, "billed": {},
                "cost_source": "billed", "resolved": True, "signal": "no_reprompt", "confidence": "low",
                "low_confidence": True,
            }
            return dec, out

        with tempfile.TemporaryDirectory() as tmp:
            log_path = Path(tmp) / "routing.jsonl"
            backup_path = Path(f"{log_path}.1")
            p1 = make_pair("mr-aaaa1111-1")
            p2 = make_pair("mr-aaaa1111-2")

            rec1, alr1 = append_routing_records(log_path, [p1], max_bytes=200)
            self.assertEqual((rec1, alr1), (1, 0))
            self.assertTrue(log_path.exists())

            # Appending p1 again + p2 rotates live -> .1 and dedups p1.
            rec2, alr2 = append_routing_records(log_path, [p1, p2], max_bytes=200)
            self.assertEqual((rec2, alr2), (1, 1))
            self.assertTrue(backup_path.exists())
            live_ids = [json.loads(l)["decision_id"] for l in log_path.read_text(encoding="utf-8").splitlines() if l]
            backup_ids = [json.loads(l)["decision_id"] for l in backup_path.read_text(encoding="utf-8").splitlines() if l]
            self.assertIn("mr-aaaa1111-2", live_ids)
            self.assertNotIn("mr-aaaa1111-1", live_ids)
            self.assertIn("mr-aaaa1111-1", backup_ids)

            # Now p1 exists ONLY in backup .1: re-appending p1 must still dedup via backup scan.
            rec3, alr3 = append_routing_records(log_path, [p1], max_bytes=200)
            self.assertEqual((rec3, alr3), (0, 1))

    def test_completeness_guard_unjudged(self) -> None:
        now = datetime(2026, 11, 1, tzinfo=timezone.utc)
        raw = [
            _make_mr(30, "feat: old at cutoff", "2026-10-01T00:00:00Z", updated_at="2026-10-01T00:00:00Z"),
            _make_mr(31, "feat: after cutoff", "2026-10-05T00:00:00Z", updated_at="2026-10-05T00:00:00Z"),
            _make_mr(32, "feat: old but reverted", "2026-10-01T00:00:00Z", updated_at="2026-10-01T00:00:00Z", merge_commit_sha="12345678abcdef"),
            _make_mr(33, 'Revert "feat: old but reverted"', "2026-10-10T00:00:00Z", description="reverts 12345678"),
            _make_mr(34, "feat: recent pending", "2026-10-25T00:00:00Z", updated_at="2026-10-25T00:00:00Z"),
        ]
        mrs = [m for r in raw if (m := normalize_mr(r)) is not None]

        limited = {c["number"]: c["status"] for c in classify_merged(mrs, now=now, rework_days=14, limit_hit=True)}
        self.assertEqual(limited[30], "unjudged")
        self.assertEqual(limited[31], "resolved")
        self.assertEqual(limited[32], "reworked")  # rework is final even at cutoff
        self.assertEqual(limited[33], "revert")
        self.assertEqual(limited[34], "pending")

        unlimited = {c["number"]: c["status"] for c in classify_merged(mrs, now=now, rework_days=14, limit_hit=False)}
        self.assertEqual(unlimited[30], "resolved")

    def test_record_merged_arg_errors(self) -> None:
        with self.assertRaises(SystemExit) as ctx:
            _run_cli(["backlog_rank.py", "--record-merged"])
        self.assertIn("--routing-log", str(ctx.exception))

        with tempfile.TemporaryDirectory() as tmp:
            bad_mrs = Path(tmp) / "bad_mrs.json"
            bad_mrs.write_text('{"wrong": []}', encoding="utf-8")
            with self.assertRaises(SystemExit) as ctx:
                _run_cli(["backlog_rank.py", "--record-merged", "--mrs-input", str(bad_mrs), "--dry-run"])
            self.assertIn("--mrs-input", str(ctx.exception))

            good_mrs = Path(tmp) / "good_mrs.json"
            good_mrs.write_text("[]", encoding="utf-8")
            with self.assertRaises(SystemExit) as ctx:
                _run_cli(["backlog_rank.py", "--record-merged", "--mrs-input", str(good_mrs), "--dry-run", "--now", "not-a-date"])
            self.assertIn("--now", str(ctx.exception))

            target = Path(tmp) / "real.jsonl"
            target.write_text("", encoding="utf-8")
            link = Path(tmp) / "link.jsonl"
            try:
                os.symlink(target, link)
            except OSError:
                self.skipTest("symlink creation not permitted in this environment")
            with self.assertRaises(SystemExit) as ctx:
                append_routing_records(link, [])
            self.assertIn("symlink", str(ctx.exception).lower())

    def test_fetch_merged_mrs_uses_client(self) -> None:
        class FakeClient:
            def __init__(self) -> None:
                self.calls: list[tuple[str, dict, int | None]] = []

            def paginate(self, path: str, params: dict | None = None, limit: int | None = None) -> list[dict]:
                self.calls.append((path, dict(params or {}), limit))
                return [
                    _make_mr(50, "feat: valid", "2026-10-10T00:00:00Z"),
                    {"iid": "bad", "state": "merged", "merged_at": "2026-10-10T00:00:00Z"},
                ]

        fake = FakeClient()
        now = datetime(2026, 11, 1, tzinfo=timezone.utc)
        mrs = fetch_merged_mrs("group/sub", client=fake, limit=50, since_days=30, now=now)
        self.assertEqual(len(mrs), 1)
        self.assertEqual(mrs[0]["number"], 50)
        self.assertEqual(len(fake.calls), 1)
        path, params, limit = fake.calls[0]
        self.assertEqual(path, "/projects/group%2Fsub/merge_requests")
        self.assertEqual(params["state"], "merged")
        self.assertEqual(params["updated_after"], "2026-10-02T00:00:00Z")
        self.assertEqual(limit, 50)

    def test_bootstrap_labels_with_tiers_does_not_exit_early(self) -> None:
        issue = make_issue(10, "Test issue", ["bug", "memory", "val:4", "spd:4", "conf:high"])
        with tempfile.TemporaryDirectory() as tmp:
            input_path = Path(tmp) / "issues.json"
            input_path.write_text(json.dumps([issue]), encoding="utf-8")
            with mock.patch("backlog_rank.bootstrap_labels") as mock_bootstrap:
                code, out, _err = _run_cli(
                    [
                        "backlog_rank.py",
                        "--project",
                        "group/repo",
                        "--bootstrap-labels",
                        "--input",
                        str(input_path),
                        "--tiers",
                        "--format",
                        "json",
                    ]
                )
        self.assertEqual(code, 0)
        mock_bootstrap.assert_called_once_with("group/repo")
        data = json.loads(out)
        self.assertTrue(data)

    def test_apply_json_with_tiers_does_not_exit_early(self) -> None:
        issue = make_issue(10, "Test issue", ["bug", "memory", "val:4", "spd:4", "conf:high"])
        with tempfile.TemporaryDirectory() as tmp:
            apply_path = Path(tmp) / "triage.json"
            apply_path.write_text("[]", encoding="utf-8")
            with (
                mock.patch("backlog_rank.fetch_open_issues", return_value=[issue]) as mock_fetch,
                mock.patch("backlog_rank.apply_triage_json", return_value=(1, 0)) as mock_apply,
            ):
                code, out, _err = _run_cli(
                    [
                        "backlog_rank.py",
                        "--project",
                        "group/repo",
                        "--apply-json",
                        str(apply_path),
                        "--tiers",
                        "--format",
                        "json",
                    ]
                )
        self.assertEqual(code, 0)
        self.assertIn("apply-json complete: 1 updated, 0 unchanged/skipped", out)
        mock_apply.assert_called_once()
        self.assertEqual(mock_fetch.call_count, 2)


class ConfidentialVisibilityTests(unittest.TestCase):
    def _sample_issues(self) -> list[dict]:
        return [
            {
                **make_issue(10, "Secret bug", ["bug", "security", "val:5", "spd:5", "conf:high"], "secret body text"),
                "confidential": True,
            },
            {
                **make_issue(11, "Secret untriaged", ["story", "memory"], "secret untriaged body"),
                "confidential": True,
            },
            make_issue(12, "Public runnable", ["story", "search", "val:4", "spd:4", "conf:high"], "public body text"),
            make_issue(13, "Public blocked by secret", ["story", "code", "val:5", "spd:4", "conf:high"], "Depends: #10"),
            make_issue(14, "Public untriaged", ["story", "hooks"], "public untriaged body"),
        ]

    def test_normalize_issue_carries_confidential(self) -> None:
        pub = normalize_issue({"iid": 1, "title": "Pub", "labels": []})
        self.assertIs(pub["confidential"], False)
        sec = normalize_issue({"iid": 2, "title": "Sec", "labels": [], "confidential": True})
        self.assertIs(sec["confidential"], True)

    def test_default_hides_confidential_across_outputs_and_drops_body(self) -> None:
        issues = self._sample_issues()
        with tempfile.TemporaryDirectory() as tmp:
            input_path = Path(tmp) / "issues.json"
            input_path.write_text(json.dumps(issues), encoding="utf-8")
            html_path = Path(tmp) / "matrix.html"

            # Table output (all + inactive)
            code, out, err = _run_cli(["backlog_rank.py", "--input", str(input_path), "--all", "--include-inactive"])
            self.assertEqual(code, 0)
            self.assertNotIn("Secret bug", out)
            self.assertNotIn("Secret untriaged", out)
            self.assertIn("Public runnable", out)
            self.assertIn("Public blocked by secret", out)
            self.assertIn("dep-blocked", out)
            self.assertIn("2 confidential issue(s) hidden", err)

            # JSON outputs: --all, --tiers, --pick, --untriaged
            for extra in (
                ["--all", "--include-inactive"],
                ["--tiers"],
                ["--pick", "4"],
                ["--untriaged"],
            ):
                code, out, err = _run_cli(["backlog_rank.py", "--input", str(input_path), *extra, "--format", "json"])
                self.assertEqual(code, 0)
                rows = json.loads(out)
                nums = {r["number"] for r in rows}
                self.assertNotIn(10, nums, f"secret #10 leaked in {extra}")
                self.assertNotIn(11, nums, f"secret #11 leaked in {extra}")
                for r in rows:
                    self.assertNotIn("body", r, f"body leaked in {extra}")
                self.assertIn("2 confidential issue(s) hidden", err)

                if extra == ["--all", "--include-inactive"]:
                    by_num = {r["number"]: r for r in rows}
                    self.assertEqual(by_num[13]["status"], "dep-blocked")
                    self.assertEqual(by_num[13]["open_deps"], [10])
                elif extra == ["--untriaged"]:
                    self.assertEqual(nums, {14})

            # Text outputs: --tiers, --pick, --untriaged
            for extra in (["--tiers"], ["--pick", "4"], ["--untriaged"]):
                code, out, err = _run_cli(["backlog_rank.py", "--input", str(input_path), *extra])
                self.assertEqual(code, 0)
                self.assertNotIn("Secret bug", out)
                self.assertNotIn("Secret untriaged", out)
                self.assertIn("2 confidential issue(s) hidden", err)

            # HTML report via CLI
            code, _out, err = _run_cli(["backlog_rank.py", "--input", str(input_path), "--html", str(html_path)])
            self.assertEqual(code, 0)
            html_text = html_path.read_text(encoding="utf-8")
            self.assertNotIn("Secret bug", html_text)
            self.assertNotIn("Secret untriaged", html_text)
            self.assertNotIn("secret body text", html_text)
            self.assertIn("Public runnable", html_text)
            self.assertIn("2 confidential issue(s) hidden", err)

        # HTML report defense-in-depth when called directly with confidential ScoredIssues
        scored, _ = compute_scores(issues)
        wave = pick_wave(scored, 4, "3+1")
        direct_html = build_html_report("example/repo", scored, wave)
        self.assertNotIn("Secret bug", direct_html)
        self.assertNotIn("Secret untriaged", direct_html)
        self.assertIn("Public runnable", direct_html)

    def test_include_confidential_shows_issues_and_still_drops_body(self) -> None:
        issues = self._sample_issues()
        with tempfile.TemporaryDirectory() as tmp:
            input_path = Path(tmp) / "issues.json"
            input_path.write_text(json.dumps(issues), encoding="utf-8")

            for extra, expect_num in (
                (["--all", "--include-inactive"], 10),
                (["--tiers"], 10),
                (["--pick", "4"], 10),
                (["--untriaged"], 11),
            ):
                code, out, err = _run_cli(
                    ["backlog_rank.py", "--input", str(input_path), "--include-confidential", *extra, "--format", "json"]
                )
                self.assertEqual(code, 0)
                rows = json.loads(out)
                nums = {r["number"] for r in rows}
                self.assertIn(expect_num, nums, f"#{expect_num} missing with --include-confidential in {extra}")
                for r in rows:
                    self.assertNotIn("body", r, f"body leaked with --include-confidential in {extra}")
                self.assertNotIn("confidential issue(s) hidden", err)

    def test_include_confidential_refused_with_html(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            input_path = Path(tmp) / "issues.json"
            input_path.write_text(json.dumps(self._sample_issues()), encoding="utf-8")
            html_path = Path(tmp) / "matrix.html"
            with self.assertRaises(SystemExit) as ctx:
                _run_cli(
                    [
                        "backlog_rank.py",
                        "--input",
                        str(input_path),
                        "--include-confidential",
                        "--html",
                        str(html_path),
                    ]
                )
            self.assertIn("--include-confidential", str(ctx.exception))
            self.assertIn("--html", str(ctx.exception))
            self.assertFalse(html_path.exists())

    def test_apply_json_works_on_confidential_issues(self) -> None:
        from backlog_rank import apply_triage_json

        issues = [
            {
                **make_issue(99, "Secret issue", ["story", "security"], "secret desc"),
                "confidential": True,
            }
        ]
        client = mock.MagicMock()
        with tempfile.TemporaryDirectory() as tmp:
            plan_path = Path(tmp) / "triage.json"
            plan_path.write_text(json.dumps({"99": {"val": 5, "spd": 4, "conf": "high"}}), encoding="utf-8")
            updated, skipped = apply_triage_json("example/repo", plan_path, issues, dry_run=False, client=client)
        self.assertEqual((updated, skipped), (1, 0))
        client.request.assert_called_once_with(
            "PUT",
            "/projects/example%2Frepo/issues/99",
            {"add_labels": "conf:high,spd:4,val:5"},
        )


if __name__ == "__main__":
    unittest.main()
