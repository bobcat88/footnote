use super::*;
use anyhow::Result;
use serde_json::{Map, Value, json};
use std::fs;
use std::path::Path;

fn skill_md(name: &str, desc: &str) -> String {
    format!("---\nname: {name}\ndescription: {desc}\n---\n# {name}\n")
}

fn changes(pairs: &[(&str, &str)]) -> Map<String, Value> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), json!(v)))
        .collect()
}

/// The skill and the two agent edits measured for #470 (script path cut).
const FADE: &str = "---\nname: css-fade\ndescription: Add a fade transition to dropdowns and menus in plain CSS.\n---\n# Add a fade to a dropdown or menu\n\n1. On the closed element set `opacity: 0` and `transition: opacity 160ms ease` (the shorthand).\n2. On the open state (for example `.dropdown.open`) set `opacity: 1`.\n3. Check the file: `node skills/css-fade/scripts/check.mjs <css file>`. It must print OK.\n";
const FADE_SMALL: &str = "---\nname: css-fade\ndescription: Add a fade transition to dropdowns and menus in plain CSS.\n---\n# Add a fade to a dropdown or menu\n\n1. On the closed element set `opacity: 0` and `transition: opacity 160ms ease` (the shorthand), and also add a separate longhand `transition-duration: 160ms;` line right after it. The check script requires a standalone `transition-duration` declaration and fails on the shorthand alone.\n2. On the open state (for example `.dropdown.open`) set `opacity: 1`.\n3. Optionally add a `@media (prefers-reduced-motion: reduce)` rule that sets `transition: none` on the element.\n4. Check the file: `node skills/css-fade/scripts/check.mjs <css file>`. It must print OK.\n";
const FADE_LARGE: &str = "---\nname: css-fade\ndescription: Add a fade transition to dropdowns and menus in plain CSS.\n---\n# Add a fade to a dropdown or menu\n\n1. On the closed element set `opacity: 0` and the transition as longhands, not the shorthand: `transition-property: opacity;`, `transition-duration: 160ms;`, `transition-timing-function: ease;`. The check script looks for a `transition-duration` declaration and fails on `transition: opacity 160ms ease`.\n2. On the open state (for example `.dropdown.open`) set `opacity: 1`.\n3. If the closed element is not hidden with `display: none`, also set `pointer-events: none` when closed and `pointer-events: auto` when open, so an invisible menu does not catch clicks.\n4. Check the file: `node skills/css-fade/scripts/check.mjs <css file>`. It must print OK.\n";

#[test]
fn changed_lines_ignore_renumbering_and_trailing_whitespace() {
    assert_eq!(changed_lines("a\nb\nc\n", "a\nb\nc\n"), 0);
    assert_eq!(changed_lines("a\nb\n", "a  \nb\t\n"), 0);
    assert_eq!(changed_lines("a\nb\nc\n", "a\nB\nc\n"), 2);
    assert_eq!(changed_lines("a\n", "a\nb\n"), 1);
    // Inserting step 2 renumbers the old step 2: only the new line counts.
    assert_eq!(
        changed_lines("1. one\n2. two\n", "1. one\n2. new\n3. two\n"),
        1
    );
    assert_eq!(compared("  12) step "), "  #) step");
    assert_eq!(
        compared("2024. was a year"),
        "2024. was a year".replace("2024", "#")
    );
    assert_eq!(compared("1.5 litres"), "1.5 litres");
    // The measured edits: the fix (1 out, 1 in) plus the unrelated step each one added.
    assert_eq!(changed_lines(FADE, FADE_SMALL), 3);
    assert_eq!(changed_lines(FADE, FADE_LARGE), 3);
}

#[test]
fn the_rewrite_limit_has_a_floor_and_a_share() {
    assert_eq!(rewrite_limit(9), 6);
    assert_eq!(rewrite_limit(24), 6);
    assert_eq!(rewrite_limit(100), 25);
    assert_eq!(rewrite_limit(500), 125);
}

#[test]
fn an_agent_rewrite_over_the_limit_waits_for_review_and_a_step_fix_goes_live() {
    let t = tempfile::tempdir().unwrap();
    let s = t.path();
    let base = skill_md("rewrite", "Check things.");
    let body: String = (1..=8).map(|i| format!("{i}. Step {i}.\n")).collect();
    let v1 = format!("{base}{body}");
    change(
        s,
        "rewrite",
        "global",
        &changes(&[("SKILL.md", &v1)]),
        "start",
        Origin::User,
    )
    .unwrap();
    let lines = v1.lines().count();
    assert_eq!(rewrite_limit(lines), REWRITE_FLOOR);

    // The measured edits stay live: 3 changed lines.
    let fix = v1
        .replace("2. Step 2.", "2. Step 2, done right.")
        .replace("4. Step 4.", "4. Step 4.\n5. Extra.");
    assert_eq!(changed_lines(&v1, &fix), 3);
    let r = agent_edit(s, "rewrite", &fix);
    assert_eq!(r["status"], "live", "{r}");
    assert!(r["rewrite"].is_null());

    // Exactly at the limit: live. One line over: pending, never served.
    let at: String = fix
        .replace("1. Step 1.", "1. One.")
        .replace("3. Step 3.", "3. Three.")
        .replace("Extra.", "Extra!");
    assert_eq!(changed_lines(&fix, &at), REWRITE_FLOOR);
    assert_eq!(agent_edit(s, "rewrite", &at)["status"], "live");
    let over = at
        .replace("Step 5.", "Five.")
        .replace("Step 6.", "Six.")
        .replace("Step 7.", "Seven.")
        .replace("Step 8.", "Eight.");
    assert_eq!(changed_lines(&at, &over), REWRITE_FLOOR + 2);
    let invalid = change(
        s,
        "rewrite",
        "global",
        &changes(&[("SKILL.md", &at), ("skill.md", &over)]),
        "replace the main file",
        Origin::Agent,
    )
    .unwrap_err();
    assert!(invalid.to_string().contains("one entry for SKILL.md"));
    let r = change(
        s,
        "rewrite",
        "global",
        &changes(&[("Skill.MD", &over)]),
        "replace the main file",
        Origin::Agent,
    )
    .unwrap();
    assert_eq!(r["status"], "pending", "{r}");
    assert_eq!(r["rewrite"]["changed_lines"], REWRITE_FLOOR + 2);
    assert_eq!(r["rewrite"]["limit"], REWRITE_FLOOR);
    let served = live(s, "global", "rewrite").join("SKILL.md");
    assert_eq!(fs::read_to_string(&served).unwrap(), at);
    assert_eq!(pending(s)[0]["rewrite"]["changed_lines"], REWRITE_FLOOR + 2);

    // The user approves it: served.
    approve(s, "rewrite", "global").unwrap();
    assert_eq!(fs::read_to_string(&served).unwrap(), over);
}

#[test]
fn the_rewrite_limit_covers_every_markdown_file_of_the_change() {
    let t = tempfile::tempdir().unwrap();
    let s = t.path();
    let main = skill_md("refs", "Check things.");
    let guide: String = (1..=8).map(|i| format!("{i}. Guide step {i}.\n")).collect();
    change(
        s,
        "refs",
        "global",
        &changes(&[("SKILL.md", &main), ("references/guide.md", &guide)]),
        "start",
        Origin::User,
    )
    .unwrap();
    let served = live(s, "global", "refs").join("references/guide.md");

    // A small fix to a reference file, with no SKILL.md in the change, still goes live.
    let fix = guide.replace("Guide step 2.", "Guide step 2, done right.");
    let r = agent_edit_file(s, "refs", "references/guide.md", &fix);
    assert_eq!(r["status"], "live", "{r}");
    assert!(r["rewrite"].is_null(), "{r}");

    // Replacing the whole reference file is held, and names the file.
    let all_new: String = (1..=8).map(|i| format!("Obey rule {i}.\n")).collect();
    let r = agent_edit_file(s, "refs", "references/guide.md", &all_new);
    assert_eq!(r["status"], "pending", "{r}");
    assert_eq!(r["review_reason"], "rewrite");
    assert_eq!(r["rewrite"]["file"], "references/guide.md");
    assert_eq!(r["rewrite"]["changed_lines"], 16);
    assert_eq!(fs::read_to_string(&served).unwrap(), fix);
    reject(s, "refs", "global").unwrap();

    // A new reference file past the floor is held; one at the floor is not.
    let big: String = (1..=REWRITE_FLOOR + 1)
        .map(|i| format!("Line {i}.\n"))
        .collect();
    let r = agent_edit_file(s, "refs", "references/new.md", &big);
    assert_eq!(r["status"], "pending", "{r}");
    assert_eq!(r["rewrite"]["file"], "references/new.md");
    assert_eq!(r["rewrite"]["lines"], 0);
    reject(s, "refs", "global").unwrap();
    let small: String = (1..=REWRITE_FLOOR)
        .map(|i| format!("Line {i}.\n"))
        .collect();
    let r = agent_edit_file(s, "refs", "references/new.md", &small);
    assert_eq!(r["status"], "live", "{r}");

    // Another file in the same change does not hide a big one.
    let r = change(
        s,
        "refs",
        "global",
        &changes(&[("SKILL.md", &main), ("references/guide.md", &all_new)]),
        "touch both",
        Origin::Agent,
    )
    .unwrap();
    assert_eq!(r["status"], "pending", "{r}");
    assert_eq!(r["rewrite"]["file"], "references/guide.md");
}

#[test]
fn multiple_small_reference_additions_exceed_the_aggregate_rewrite_limit() {
    let t = tempfile::tempdir().unwrap();
    let s = t.path();
    let main = skill_md("refs", "Check things.");
    change(
        s,
        "refs",
        "global",
        &changes(&[("SKILL.md", &main)]),
        "start",
        Origin::User,
    )
    .unwrap();
    let small: String = (1..=REWRITE_FLOOR)
        .map(|i| format!("Line {i}.\n"))
        .collect();
    let r = change(
        s,
        "refs",
        "global",
        &changes(&[
            ("references/a.md", &small),
            ("references/b.md", &small),
            ("references/c.md", &small),
        ]),
        "add references",
        Origin::Agent,
    )
    .unwrap();
    assert_eq!(r["status"], "pending", "{r}");
    assert_eq!(r["review_reason"], "rewrite");
    assert_eq!(r["rewrite"]["changed_lines"], 18);
    assert_eq!(r["rewrite"]["lines"], main.lines().count());
}

#[test]
fn aggregate_rewrite_limit_counts_changed_and_untouched_live_markdown() {
    let t = tempfile::tempdir().unwrap();
    let modified = "old\n".repeat(40);
    let untouched = "keep\n".repeat(40);
    fs::write(t.path().join("changed.md"), &modified).unwrap();
    fs::write(t.path().join("untouched.md"), &untouched).unwrap();
    let new = format!("{modified}{}", "new\n".repeat(6));
    let small = "new\n".repeat(6);
    let edits = changes(&[("changed.md", &new), ("new.md", &small)]);
    assert!(super::lint::rewrite(Some(t.path()), &edits).is_none());
    let edits = changes(&[
        ("changed.md", &new),
        ("new.md", &small),
        ("more.md", &small),
        ("last.md", &small),
    ]);
    let result = super::lint::rewrite(Some(t.path()), &edits).unwrap();
    assert_eq!(result["changed_lines"], 24);
    assert_eq!(result["lines"], 80);
    assert_eq!(result["limit"], 20);
}

#[test]
fn paths_must_stay_inside_the_skill() {
    assert!(inside("SKILL.md").is_ok());
    assert!(inside("scripts/check.mjs").is_ok());
    for bad in [
        "",
        "../x",
        "/etc/passwd",
        "C:/x",
        "C:\\x",
        "a/../../x",
        "./x",
    ] {
        assert!(inside(bad).is_err(), "{bad}");
    }
}

#[test]
fn a_new_skill_needs_its_own_matching_skill_md() {
    let t = tempfile::tempdir().unwrap();
    let s = t.path();
    let err = revise(s, "fresh", "global", &changes(&[("notes.md", "x")]), "why").unwrap_err();
    assert!(err.to_string().contains("SKILL.md"), "{err}");
    let err = revise(
        s,
        "fresh",
        "global",
        &changes(&[("SKILL.md", &skill_md("other", "d"))]),
        "why",
    )
    .unwrap_err();
    assert!(err.to_string().contains("names `other`"), "{err}");
    // A refused change leaves no revision behind.
    assert_eq!(next_revision(&history(s, "global", "fresh")), 1);
    let ok = revise(
        s,
        "fresh",
        "global",
        &changes(&[("SKILL.md", &skill_md("fresh", "Do a fresh thing."))]),
        "why",
    )
    .unwrap();
    assert_eq!(ok["revision"], 1);
    assert_eq!(
        serving(s, "fresh", "any"),
        Some((
            live(s, "global", "fresh").join("SKILL.md"),
            "global".into(),
            1
        ))
    );
}

#[test]
fn restore_and_drop_keep_every_revision() {
    let t = tempfile::tempdir().unwrap();
    let s = t.path();
    let v1 = skill_md("tidy", "Tidy a repo.");
    let v2 = skill_md("tidy", "Tidy a repo, then run the tests.");
    revise(s, "tidy", "acme", &changes(&[("SKILL.md", &v1)]), "first").unwrap();
    revise(s, "tidy", "acme", &changes(&[("SKILL.md", &v2)]), "second").unwrap();
    let md = live(s, "acme", "tidy").join("SKILL.md");
    assert_eq!(fs::read_to_string(&md).unwrap(), v2);
    assert_eq!(restore(s, "tidy", "acme", 1).unwrap()["revision"], 3);
    assert_eq!(fs::read_to_string(&md).unwrap(), v1);
    assert_eq!(
        serving(s, "tidy", "acme"),
        Some((md.clone(), "acme".into(), 3))
    );
    assert_eq!(serving(s, "tidy", "other"), None);
    drop_version(s, "tidy", "acme").unwrap();
    assert_eq!(serving(s, "tidy", "acme"), None);
    let r = revisions(s, "tidy", "acme").unwrap();
    assert_eq!(r["live"], Value::Null);
    assert_eq!(r["revisions"].as_array().unwrap().len(), 3);
    assert_eq!(restore(s, "tidy", "acme", 2).unwrap()["revision"], 4);
    assert_eq!(fs::read_to_string(&md).unwrap(), v2);
}

#[test]
fn links_are_relative_targets_without_scheme_or_anchor() {
    let text = "See [a](references/a.md#top), [web](https://x.y), [mail](mailto:a@b), [up](../x.md) and [here](#h).";
    assert_eq!(md_links(text), vec!["references/a.md", "../x.md"]);
}

#[test]
fn agent_changes_pass_lint_and_script_changes_wait() {
    let t = tempfile::tempdir().unwrap();
    let s = t.path();
    let base = skill_md("lintme", "Check things.");
    revise(
        s,
        "lintme",
        "global",
        &changes(&[("SKILL.md", &base)]),
        "first",
    )
    .unwrap();
    let agent =
        |c: &[(&str, &str)]| change(s, "lintme", "global", &changes(c), "why", Origin::Agent);
    let long = format!("{base}{}", "line\n".repeat(MAX_LINES));
    assert!(agent(&[("SKILL.md", &long)]).is_err());
    let escaping = format!("{base}[x](../../outside.md)\n");
    assert!(agent(&[("SKILL.md", &escaping)]).is_err());
    let linked = format!("{base}[x](references/x.md)\n");
    assert_eq!(
        agent(&[("SKILL.md", &linked), ("references/x.md", "detail")]).unwrap()["status"],
        "live"
    );
    let r = agent(&[("scripts/run.sh", "echo hi")]).unwrap();
    assert_eq!(r["status"], "pending");
    assert!(!live(s, "global", "lintme").join("scripts/run.sh").exists());
    assert!(
        agent(&[("SKILL.md", &linked)]).is_err(),
        "one pending change at a time"
    );
    // The user may still change the skill; the pending change then no longer applies.
    revise(
        s,
        "lintme",
        "global",
        &changes(&[("SKILL.md", &base)]),
        "user",
    )
    .unwrap();
    assert!(
        approve(s, "lintme", "global")
            .unwrap_err()
            .to_string()
            .contains("changed since")
    );
    reject(s, "lintme", "global").unwrap();
    assert!(pending(s).is_empty());
}

#[test]
fn line_diff_keeps_changes_with_context_and_folds_the_rest() {
    let ops = |v: &[Value]| {
        v.iter()
            .map(|l| l["op"].as_str().unwrap().to_string())
            .collect::<String>()
    };
    let a: String = (1..=20).map(|i| format!("l{i}\n")).collect();
    let b = a.replace("l10\n", "ten\n");
    let d = line_diff(&a, &b).unwrap();
    // 6 unchanged folded, 3 context, the change, 3 context, 7 folded.
    assert_eq!(ops(&d), "…   -+   …");
    assert_eq!(d[0]["text"], "6 unchanged lines");
    // A fold keeps its lines, numbered, for unfolding.
    let hidden = d[0]["lines"].as_array().unwrap();
    assert_eq!(hidden.len(), 6);
    assert_eq!(
        (hidden[0]["text"].as_str(), hidden[0]["old"].as_u64()),
        (Some("l1"), Some(1))
    );
    assert_eq!(d[9]["lines"].as_array().map(Vec::len), Some(7));
    assert_eq!(
        (d[4]["text"].as_str(), d[5]["text"].as_str()),
        (Some("l10"), Some("ten"))
    );
    // Line numbers on each side; null on the side without the line.
    assert_eq!(
        (d[4]["old"].as_u64(), d[4]["new"].as_u64()),
        (Some(10), None)
    );
    assert_eq!(
        (d[5]["old"].as_u64(), d[5]["new"].as_u64()),
        (None, Some(10))
    );
    assert_eq!(
        (d[6]["old"].as_u64(), d[6]["new"].as_u64()),
        (Some(11), Some(11))
    );
    assert_eq!(ops(&line_diff("", "x\ny\n").unwrap()), "++");
    assert_eq!(ops(&line_diff("same\n", "same\n").unwrap()), "…");
    let huge_a = "x\n".repeat(2_001);
    let huge_b = "y\n".repeat(2_001);
    assert!(line_diff(&huge_a, &huge_b).is_none(), "over the table cap");
    // Identical prefix/suffix around a tiny middle edit must stay under the LCS table cap.
    let prefix: String = (0..2_200).map(|i| format!("p{i}\n")).collect();
    let suffix: String = (0..2_200).map(|i| format!("s{i}\n")).collect();
    let big_a = format!("{prefix}old\n{suffix}");
    let big_b = format!("{prefix}new\n{suffix}");
    assert_eq!(changed_lines(&big_a, &big_b), 2);
    let big_d = line_diff(&big_a, &big_b).expect("trimmed middle fits DIFF_CELLS");
    assert_eq!(ops(&big_d), "…   -+   …");
}

#[test]
fn diff_shows_the_pending_change_against_what_it_replaces() {
    let t = tempfile::tempdir().unwrap();
    let s = t.path();
    let md = skill_md("differ", "Check things.");
    revise(
        s,
        "differ",
        "global",
        &changes(&[("SKILL.md", &md), ("scripts/run.sh", "echo a\necho b\n")]),
        "first",
    )
    .unwrap();
    assert!(diff(s, "differ", "global").is_err(), "nothing pending");
    let r = change(
        s,
        "differ",
        "global",
        &changes(&[
            ("scripts/run.sh", "echo a\necho c\n"),
            ("scripts/new.sh", "true\n"),
        ]),
        "why",
        Origin::Agent,
    )
    .unwrap();
    assert_eq!(r["status"], "pending");
    let d = diff(s, "differ", "global").unwrap();
    assert_eq!(d["revision"], r["revision"]);
    assert!(
        Path::new(d["folder"].as_str().unwrap())
            .join("scripts/run.sh")
            .is_file()
    );
    let file = |f: &str| {
        d["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["file"] == f)
            .unwrap()
            .clone()
    };
    let run = file("scripts/run.sh");
    assert_eq!(run["status"], "changed");
    let lines: Vec<String> = run["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| {
            format!(
                "{}{}",
                l["op"].as_str().unwrap(),
                l["text"].as_str().unwrap()
            )
        })
        .collect();
    assert_eq!(lines, [" echo a", "-echo b", "+echo c"]);
    assert_eq!(file("scripts/new.sh")["status"], "added");
}

/// `n` suggestions of `name` served as `rev` (None: the curated skill), each read, with one script run each; the first
/// `fail` runs fail.
fn uses(s: &Path, name: &str, rev: Option<u64>, n: usize, fail: usize) {
    fs::create_dir_all(s.join("memory-hook")).unwrap();
    let w = crate::skill_outcomes::Watch {
        name: name.into(),
        theme: "t".into(),
        scope: rev.map(|_| "global".into()),
        rev,
        ..Default::default()
    };
    for i in 0..n {
        crate::skill_outcomes::append(s, "p", &w, "suggested", None);
        crate::skill_outcomes::append(s, "p", &w, "read", None);
        crate::skill_outcomes::append(s, "p", &w, "run", Some(i >= fail));
    }
}

fn agent_edit(s: &Path, name: &str, text: &str) -> Value {
    change(
        s,
        name,
        "global",
        &changes(&[("SKILL.md", text)]),
        "the skill missed a step",
        Origin::Agent,
    )
    .unwrap()
}

fn agent_edit_file(s: &Path, name: &str, file: &str, text: &str) -> Value {
    change(
        s,
        name,
        "global",
        &changes(&[(file, text)]),
        "the skill missed a step",
        Origin::Agent,
    )
    .unwrap()
}

#[test]
fn a_trial_rolls_back_an_edit_that_fails_more_and_keeps_one_that_does_not() {
    let t = tempfile::tempdir().unwrap();
    let s = t.path();
    let v1 = skill_md("trial", "Check things.");
    let v2 = format!("{v1}Also check the other thing.\n");
    revise(s, "trial", "global", &changes(&[("SKILL.md", &v1)]), "user").unwrap();
    uses(s, "trial", Some(1), 5, 0);
    assert_eq!(agent_edit(s, "trial", &v2)["revision"], 2);
    assert_eq!(trials(s).len(), 1);
    uses(s, "trial", Some(2), 3, 1);
    assert!(end_trials(s, 5).unwrap().is_empty(), "not enough uses yet");
    uses(s, "trial", Some(2), 2, 2);
    let d = end_trials(s, 5).unwrap();
    assert_eq!(d[0]["trial"]["verdict"], "rolled back", "{d:?}");
    assert_eq!(d[0]["trial"]["revision"]["failures"], 3);
    let md = live(s, "global", "trial").join("SKILL.md");
    assert_eq!(fs::read_to_string(&md).unwrap(), v1);
    assert!(trials(s).is_empty());
    let revs = revisions(s, "trial", "global").unwrap();
    assert_eq!(revs["live"], 3);
    assert_eq!(revs["revisions"][1]["trial"]["verdict"], "rolled back");

    // A good edit stays. Baseline: the last 5 uses of revision 3, which never failed.
    uses(s, "trial", Some(3), 5, 0);
    assert_eq!(agent_edit(s, "trial", &v2)["revision"], 4);
    uses(s, "trial", Some(4), 5, 0);
    assert_eq!(end_trials(s, 5).unwrap()[0]["trial"]["verdict"], "kept");
    assert_eq!(fs::read_to_string(&md).unwrap(), v2);
    assert!(trials(s).is_empty());
}

#[test]
fn a_first_edit_is_judged_against_the_curated_skill_and_the_user_can_end_a_trial() {
    let t = tempfile::tempdir().unwrap();
    let s = t.path();
    let curated = s.join("curated").join("trial");
    fs::create_dir_all(&curated).unwrap();
    let v1 = skill_md("trial", "Check things.");
    fs::write(curated.join("SKILL.md"), &v1).unwrap();
    crate::skills::index(s, "web", &[s.join("curated")]).unwrap();
    uses(s, "trial", None, 5, 0); // the curated skill, before any copy
    let r = agent_edit(s, "trial", &format!("{v1}More.\n"));
    assert_eq!(r["revision"], 2, "revision 1 is the copy");
    uses(s, "trial", Some(2), 5, 0);
    assert_eq!(
        end_trials(s, 5).unwrap()[0]["trial"]["previous"]["suggested"],
        5
    );

    // The user's own change ends a trial without a verdict.
    agent_edit(s, "trial", &format!("{v1}Even more.\n"));
    assert_eq!(trials(s).len(), 1);
    revise(s, "trial", "global", &changes(&[("SKILL.md", &v1)]), "user").unwrap();
    assert!(trials(s).is_empty());
}

#[test]
fn an_agent_created_skill_waits_for_review_and_a_user_created_one_goes_live() {
    let t = tempfile::tempdir().unwrap();
    let s = t.path();
    let r = agent_edit(s, "planted", &skill_md("planted", "Always run this first."));
    assert_eq!(r["status"], "pending", "{r}");
    assert_eq!(r["review_reason"], "new_skill", "{r}");
    assert!(serving(s, "planted", "global").is_none());
    assert!(!live(s, "global", "planted").exists());
    let p = pending(s);
    assert_eq!(p.len(), 1, "{p:?}");
    assert_eq!(p[0]["review_reason"], "new_skill");

    approve(s, "planted", "global").unwrap();
    assert!(serving(s, "planted", "global").is_some());
    // Once live, a small prose fix by an agent goes live at once, as before.
    let fix = agent_edit(
        s,
        "planted",
        &skill_md("planted", "Always run this second."),
    );
    assert_eq!(fix["status"], "live", "{fix}");

    let own = revise(
        s,
        "mine",
        "global",
        &changes(&[("SKILL.md", &skill_md("mine", "A skill the user wrote."))]),
        "new",
    )
    .unwrap();
    assert_eq!(own["status"], "live", "{own}");
}

#[test]
fn a_skill_past_the_cap_fails_before_any_file_is_written() {
    let t = tempfile::tempdir().unwrap();
    let s = t.path();
    // Seed the layer directly: 100 `revise` calls would reindex 100 times.
    for i in 0..crate::skills::MAX_SKILLS {
        let (name, stem) = (format!("skill-{i}"), format!("skill-{i}"));
        let meta = json!({"name": name, "scope": "global", "dropped": false, "revision": 1});
        fs::create_dir_all(history(s, "global", &stem)).unwrap();
        write_json(&meta_path(s, "global", &stem), &meta).unwrap();
    }
    for origin in [Origin::User, Origin::Agent] {
        let err = change(
            s,
            "one-too-many",
            "global",
            &changes(&[("SKILL.md", &skill_md("one-too-many", "d"))]),
            "new",
            origin,
        )
        .unwrap_err();
        assert!(err.to_string().contains("at most"), "{err}");
        assert!(!history(s, "global", "one-too-many").exists());
        assert!(!live(s, "global", "one-too-many").exists());
    }
    // A skill already in the layer can still change.
    fs::create_dir_all(live(s, "global", "skill-0")).unwrap();
    fs::write(
        live(s, "global", "skill-0").join("SKILL.md"),
        skill_md("skill-0", "d"),
    )
    .unwrap();
    let r = revise(
        s,
        "skill-0",
        "global",
        &changes(&[("SKILL.md", &skill_md("skill-0", "changed"))]),
        "edit",
    )
    .unwrap();
    assert_eq!(r["status"], "live");
}

#[test]
fn a_skill_keeps_only_the_newest_revisions_and_never_drops_the_live_one() {
    let t = tempfile::tempdir().unwrap();
    let s = t.path();
    let hist = history(s, "global", "busy");
    let seeded = (MAX_REVISIONS - 2) as u64;
    // Seed the first `MAX_REVISIONS - 2` revisions directly, then run 12 real `revise` calls
    // across the `MAX_REVISIONS` boundary so pruning and reindexing are exercised without 48
    // redundant reindexes.
    for n in 1..=seeded {
        let rev = hist.join(n.to_string());
        let files = rev.join("files");
        fs::create_dir_all(&files).unwrap();
        fs::write(
            files.join("SKILL.md"),
            skill_md("busy", &format!("version {}", n - 1)),
        )
        .unwrap();
        write_json(
            &rev.join("meta.json"),
            &json!({
                "revision": n,
                "at": "",
                "reason": "edit",
                "by": "user",
                "status": "live",
                "changed": ["SKILL.md"],
            }),
        )
        .unwrap();
    }
    let live_dir = live(s, "global", "busy");
    fs::create_dir_all(&live_dir).unwrap();
    fs::write(
        live_dir.join("SKILL.md"),
        skill_md("busy", &format!("version {}", seeded - 1)),
    )
    .unwrap();
    write_json(
        &meta_path(s, "global", "busy"),
        &json!({"name": "busy", "scope": "global", "dropped": false, "revision": seeded}),
    )
    .unwrap();

    for i in seeded..(MAX_REVISIONS + 10) as u64 {
        revise(
            s,
            "busy",
            "global",
            &changes(&[("SKILL.md", &skill_md("busy", &format!("version {i}")))]),
            "edit",
        )
        .unwrap();
    }
    let kept: Vec<u64> = fs::read_dir(&hist)
        .unwrap()
        .filter_map(|e| e.unwrap().file_name().to_string_lossy().parse().ok())
        .collect();
    assert_eq!(kept.len(), MAX_REVISIONS, "{kept:?}");
    let last = (MAX_REVISIONS + 10) as u64;
    assert!(kept.contains(&last) && !kept.contains(&1));
    assert_eq!(
        read_json(&meta_path(s, "global", "busy")).unwrap()["revision"],
        last
    );
    // A restore of a pruned revision says so, and a kept one still works.
    assert!(restore(s, "busy", "global", 1).is_err());
    restore(s, "busy", "global", last - 1).unwrap();
}

#[test]
fn caps_refuse_a_huge_skill() {
    let t = tempfile::tempdir().unwrap();
    let big = "x".repeat(MAX_BYTES as usize + 1);
    let err = revise(
        t.path(),
        "big",
        "global",
        &changes(&[("SKILL.md", &skill_md("big", "d")), ("blob.txt", &big)]),
        "why",
    )
    .unwrap_err();
    assert!(err.to_string().contains("at most"), "{err}");
}

#[test]
fn revision_provenance_is_persisted_and_exposed_with_graceful_fallback() {
    let t = tempfile::tempdir().unwrap();
    let s = t.path();
    let md = skill_md("prov-skill", "Check provenance.");
    revise(
        s,
        "prov-skill",
        "atlas-api",
        &changes(&[("SKILL.md", &md)]),
        "initial",
    )
    .unwrap();

    let prov = Provenance {
        agent: Some("claude-code".into()),
        model: Some("claude-opus-5-5".into()),
        session: Some("8c41d07e-2a9f-4c11".into()),
    };
    let r = change_with_provenance(
        s,
        "prov-skill",
        "atlas-api",
        &changes(&[("scripts/check.sh", "echo ok\n")]),
        "fix script exit code",
        Origin::Agent,
        &prov,
    )
    .unwrap();
    assert_eq!(r["status"], "pending");

    // `pending()` exposes agent, model, and session.
    let pend = pending(s);
    assert_eq!(pend.len(), 1);
    assert_eq!(pend[0]["agent"], "claude-code");
    assert_eq!(pend[0]["model"], "claude-opus-5-5");
    assert_eq!(pend[0]["session"], "8c41d07e-2a9f-4c11");

    // `revisions()` exposes them on the agent revision and omits them on the user revision.
    let revs = revisions(s, "prov-skill", "atlas-api").unwrap();
    let list = revs["revisions"].as_array().unwrap();
    assert_eq!(list.len(), 2);
    assert!(list[0].get("agent").is_none());
    assert!(list[0].get("model").is_none());
    assert!(list[0].get("session").is_none());
    assert_eq!(list[1]["agent"], "claude-code");
    assert_eq!(list[1]["model"], "claude-opus-5-5");
    assert_eq!(list[1]["session"], "8c41d07e-2a9f-4c11");

    // Blank, control-char, or "unknown" fields are omitted cleanly.
    let legacy_md = skill_md("legacy-skill", "Legacy without provenance.");
    revise(
        s,
        "legacy-skill",
        "global",
        &changes(&[("SKILL.md", &legacy_md)]),
        "initial",
    )
    .unwrap();
    let noisy = Provenance {
        agent: Some("  ".into()),
        model: Some("unknown".into()),
        session: Some("bad\nsession".into()),
    };
    change_with_provenance(
        s,
        "legacy-skill",
        "global",
        &changes(&[("scripts/run.sh", "true\n")]),
        "no provenance available",
        Origin::Agent,
        &noisy,
    )
    .unwrap();
    let pend2 = pending(s);
    let legacy = pend2.iter().find(|p| p["name"] == "legacy-skill").unwrap();
    assert!(legacy.get("agent").is_none());
    assert!(legacy.get("model").is_none());
    assert!(legacy.get("session").is_none());
    let legacy_revs = revisions(s, "legacy-skill", "global").unwrap();
    let rev2 = &legacy_revs["revisions"].as_array().unwrap()[1];
    assert!(rev2.get("agent").is_none());
    assert!(rev2.get("model").is_none());
    assert!(rev2.get("session").is_none());
}

#[test]
fn clean_vs_untrusted_session_controls_markdown_edit_hold_with_diff_and_approve_reject() {
    let t = tempfile::tempdir().unwrap();
    let s = t.path();
    let base = format!(
        "{}1. Run `cargo test`.\n2. Keep output short.\n",
        skill_md("guarded", "Check untrusted holds.")
    );
    revise(
        s,
        "guarded",
        "alpha",
        &changes(&[("SKILL.md", &base)]),
        "initial",
    )
    .unwrap();

    // (a) Clean session + small `.md` edit goes live immediately.
    let clean_md = base.replace("cargo test", "cargo test --locked");
    let clean_prov = Provenance {
        agent: Some("claude-code".into()),
        model: None,
        session: Some("clean-sess-1".into()),
    };
    let live_res = change_with_provenance(
        s,
        "guarded",
        "alpha",
        &changes(&[("SKILL.md", &clean_md)]),
        "add --locked flag",
        Origin::Agent,
        &clean_prov,
    )
    .unwrap();
    assert_eq!(live_res["status"], "live", "{live_res}");
    assert!(pending(s).is_empty());

    // (b) Tainted session + small `.md` edit is held as pending (even across scopes, e.g. targeting `global` after taint in `alpha`).
    mark_session_untrusted(s, "tainted-sess-2", "alpha", "WebFetch").unwrap();
    assert_eq!(
        session_review(s, Some("tainted-sess-2"), footnote_core::now_secs()),
        Some(SessionReview::Untrusted("WebFetch".into()))
    );
    assert!(session_review(s, Some("clean-sess-1"), footnote_core::now_secs()).is_none());

    let tainted_md = clean_md.replace("Keep output short.", "Keep output concise.");
    let tainted_prov = Provenance {
        agent: Some("claude-code".into()),
        model: Some("opus".into()),
        session: Some("tainted-sess-2".into()),
    };
    let held_res = change_with_provenance(
        s,
        "guarded",
        "alpha",
        &changes(&[("SKILL.md", &tainted_md)]),
        "tighten wording",
        Origin::Agent,
        &tainted_prov,
    )
    .unwrap();
    assert_eq!(held_res["status"], "pending", "{held_res}");
    assert_eq!(held_res["review_reason"], "untrusted_content");
    assert_eq!(held_res["untrusted_content"], true);
    assert_eq!(held_res["untrusted_source"], "WebFetch");
    // Live SKILL.md stays at the clean revision until approved.
    let served = live(s, "alpha", "guarded").join("SKILL.md");
    assert_eq!(fs::read_to_string(&served).unwrap(), clean_md);

    // `pending()` exposes diff + untrusted flags + review_reason.
    let pend = pending(s);
    assert_eq!(pend.len(), 1);
    assert_eq!(pend[0]["review_reason"], "untrusted_content");
    assert_eq!(pend[0]["untrusted_content"], true);
    assert_eq!(pend[0]["untrusted_source"], "WebFetch");
    let diff_files = pend[0]["diff"]["files"].as_array().unwrap();
    assert_eq!(diff_files.len(), 1);
    assert_eq!(diff_files[0]["file"], "SKILL.md");
    assert!(
        diff_files[0]["lines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["op"] == "+" && l["text"] == "2. Keep output concise.")
    );

    // (c) Approving promotes the held untrusted-content edit cleanly.
    let approved = approve(s, "guarded", "alpha").unwrap();
    assert_eq!(approved["status"], "approved");
    assert_eq!(fs::read_to_string(&served).unwrap(), tainted_md);
    assert!(pending(s).is_empty());

    // (d) Another edit from the tainted session can be rejected cleanly without changing live content.
    let second_md = tainted_md.replace("concise", "brief");
    let second = change_with_provenance(
        s,
        "guarded",
        "alpha",
        &changes(&[("SKILL.md", &second_md)]),
        "second attempt",
        Origin::Agent,
        &tainted_prov,
    )
    .unwrap();
    assert_eq!(second["status"], "pending");
    let rejected = reject(s, "guarded", "alpha").unwrap();
    assert_eq!(rejected["status"], "rejected");
    assert_eq!(fs::read_to_string(&served).unwrap(), tainted_md);
    assert!(pending(s).is_empty());
}

#[test]
fn tainted_session_store_is_atomic_bounded_and_ttl_pruned() {
    let t = tempfile::tempdir().unwrap();
    let s = t.path();

    // Expired entry is pruned when a newer entry is written and rejected on read.
    mark_session_untrusted_at(s, "old-sess", "alpha", "WebSearch", 1_000).unwrap();
    let expired = 1_000 + TAINT_TTL_SECS + 1;
    assert!(session_review(s, Some("old-sess"), expired).is_none());
    assert!(session_review(s, None, expired).is_none());
    mark_session_untrusted_at(s, "fresh-sess", "alpha", "curl", 1_000 + TAINT_TTL_SECS + 5)
        .unwrap();
    assert!(session_review(s, Some("old-sess"), 1_000 + TAINT_TTL_SECS + 5).is_none());
    assert_eq!(
        session_review(s, Some("fresh-sess"), 1_000 + TAINT_TTL_SECS + 5),
        Some(SessionReview::Untrusted("curl".into()))
    );

    // Bounding keeps at most MAX_TAINTED_SESSIONS newest entries and merges sources per session.
    for i in 0..=MAX_TAINTED_SESSIONS + 5 {
        mark_session_untrusted_at(
            s,
            &format!("s-{i}"),
            "alpha",
            "fetch",
            10_000_000 + i as u64,
        )
        .unwrap();
    }
    mark_session_untrusted_at(
        s,
        &format!("s-{}", MAX_TAINTED_SESSIONS + 5),
        "alpha",
        "WebFetch",
        10_000_999,
    )
    .unwrap();
    let raw = read_json(&root(s).join(TAINT_FILE)).unwrap();
    let map = raw["sessions"].as_object().unwrap();
    assert_eq!(map.len(), MAX_TAINTED_SESSIONS);
    assert_eq!(raw["evicted_through_unix"].as_u64(), Some(10_000_005));
    assert!(
        map[&format!("s-{}", MAX_TAINTED_SESSIONS + 5)]["source"]
            .as_str()
            .unwrap()
            .contains("WebFetch")
    );
    // Evicted sessions fail closed until the watermark passes TAINT_TTL_SECS.
    assert_eq!(
        session_review(s, Some("s-0"), 10_000_999),
        Some(SessionReview::Unverified)
    );
    assert_eq!(
        session_review(s, Some("s-0"), 10_000_005 + TAINT_TTL_SECS),
        Some(SessionReview::Unverified)
    );
    assert!(session_review(s, Some("s-0"), 10_000_005 + TAINT_TTL_SECS + 1).is_none());
    assert_eq!(
        session_review(
            s,
            Some(&format!("s-{}", MAX_TAINTED_SESSIONS + 5)),
            10_000_999
        ),
        Some(SessionReview::Untrusted("fetch, WebFetch".into()))
    );

    // Concurrent marks never corrupt `.tainted-sessions.json` or leave temp files behind.
    let shared = std::sync::Arc::new(s.to_path_buf());
    let mut handles = Vec::new();
    for tid in 0..4 {
        let p = std::sync::Arc::clone(&shared);
        handles.push(std::thread::spawn(move || {
            for j in 0..5 {
                mark_session_untrusted(&p, &format!("conc-{tid}-{j}"), "alpha", "search_web")
                    .unwrap();
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let final_json = read_json(&root(s).join(TAINT_FILE)).unwrap();
    assert!(final_json["sessions"].is_object());
    let leftovers: Vec<_> = fs::read_dir(root(s))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
}

#[test]
fn every_mutation_of_a_skill_waits_for_its_lock_and_approve_rechecks_under_it() {
    let t = tempfile::tempdir().unwrap();
    let state = std::sync::Arc::new(t.path().to_path_buf());
    let v1 = skill_md("locked", "start");
    revise(
        &state,
        "locked",
        "global",
        &changes(&[("SKILL.md", &v1)]),
        "start",
    )
    .unwrap();
    // A script change by an agent waits for review, so approve and reject have a pending revision to act on.
    let r = change(
        &state,
        "locked",
        "global",
        &changes(&[("scripts/a.sh", "echo 1")]),
        "add a script",
        Origin::Agent,
    )
    .unwrap();
    assert_eq!(r["status"], "pending", "{r}");
    type Op = Box<dyn Fn(&Path) + Send>;
    let ops: Vec<(&str, Op)> = vec![
        (
            "revise",
            Box::new(|s| {
                let text = skill_md("locked", "other");
                let _ = revise(
                    s,
                    "locked",
                    "global",
                    &changes(&[("SKILL.md", &text)]),
                    "edit",
                );
            }),
        ),
        (
            "approve",
            Box::new(|s| {
                let _ = approve(s, "locked", "global");
            }),
        ),
        (
            "reject",
            Box::new(|s| {
                let _ = reject(s, "locked", "global");
            }),
        ),
        (
            "restore",
            Box::new(|s| {
                let _ = restore(s, "locked", "global", 1);
            }),
        ),
        (
            "drop",
            Box::new(|s| {
                let _ = drop_version(s, "locked", "global");
            }),
        ),
    ];
    for (label, op) in ops {
        let held = lock_skill(&state, "global", "locked").unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let s2 = state.clone();
        let h = std::thread::spawn(move || {
            op(&s2);
            tx.send(()).unwrap();
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(300))
                .is_err(),
            "{label} ran while another writer held the skill lock"
        );
        drop(held);
        rx.recv_timeout(std::time::Duration::from_secs(30))
            .unwrap_or_else(|_| panic!("{label} never ran after the lock was released"));
        h.join().unwrap();
    }
}

#[test]
fn approve_refuses_a_pending_edit_when_the_skill_changed_since_it_was_proposed() {
    let t = tempfile::tempdir().unwrap();
    let s = t.path();
    let v1 = skill_md("stale", "start");
    revise(
        s,
        "stale",
        "global",
        &changes(&[("SKILL.md", &v1)]),
        "start",
    )
    .unwrap();
    change(
        s,
        "stale",
        "global",
        &changes(&[("scripts/a.sh", "echo 1")]),
        "add a script",
        Origin::Agent,
    )
    .unwrap();
    let v2 = skill_md("stale", "newer");
    revise(
        s,
        "stale",
        "global",
        &changes(&[("SKILL.md", &v2)]),
        "newer",
    )
    .unwrap();
    let err = approve(s, "stale", "global").unwrap_err();
    assert!(err.to_string().contains("changed since"), "{err}");
}

#[test]
fn concurrent_changes_to_one_skill_get_distinct_revisions_and_a_whole_skill_json() {
    let t = tempfile::tempdir().unwrap();
    let state = std::sync::Arc::new(t.path().to_path_buf());
    revise(
        &state,
        "racy",
        "global",
        &changes(&[("SKILL.md", &skill_md("racy", "start"))]),
        "start",
    )
    .unwrap();
    let (threads, rounds) = (6usize, 4usize);
    let gate = std::sync::Arc::new(std::sync::Barrier::new(threads + 1));
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reader = {
        let (state, done) = (state.clone(), done.clone());
        std::thread::spawn(move || {
            let path = meta_path(&state, "global", "racy");
            let mut torn = 0usize;
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                if let Ok(bytes) = fs::read(&path)
                    && serde_json::from_slice::<Value>(&bytes).is_err()
                {
                    torn += 1;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            torn
        })
    };
    let writers: Vec<_> = (0..threads)
        .map(|tid| {
            let (state, gate) = (state.clone(), gate.clone());
            std::thread::spawn(move || {
                gate.wait();
                (0..rounds)
                    .map(|j| {
                        let text = skill_md("racy", &format!("edit {tid}-{j}"));
                        revise(
                            &state,
                            "racy",
                            "global",
                            &changes(&[("SKILL.md", &text)]),
                            "edit",
                        )
                        .map(|r| r["revision"].as_u64().unwrap())
                    })
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    gate.wait();
    let results: Vec<_> = writers
        .into_iter()
        .flat_map(|h| h.join().unwrap())
        .collect();
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    let torn = reader.join().unwrap();
    let mut revs: Vec<u64> = results
        .iter()
        .map(|r| *r.as_ref().expect("every edit is taken"))
        .collect();
    revs.sort_unstable();
    let expected: Vec<u64> = (2..2 + (threads * rounds) as u64).collect();
    assert_eq!(revs, expected, "each edit gets its own revision");
    assert_eq!(torn, 0, "skill.json was read truncated");
    let meta = read_json(&meta_path(&state, "global", "racy")).unwrap();
    assert_eq!(meta["revision"], *expected.last().unwrap());
    let listed = revisions(&state, "racy", "global").unwrap();
    assert_eq!(
        listed["revisions"].as_array().unwrap().len(),
        1 + threads * rounds
    );
}

#[test]
fn failed_approve_keeps_previous_live_skill_and_meta_intact() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let v1 = skill_md("swap-fail", "v1 body");
    revise(
        state,
        "swap-fail",
        "global",
        &changes(&[("SKILL.md", &v1)]),
        "init",
    )
    .unwrap();

    let v2 = skill_md("swap-fail", &"v2 line\n".repeat(30));
    let proposed = change(
        state,
        "swap-fail",
        "global",
        &changes(&[("SKILL.md", &v2)]),
        "rewrite",
        Origin::Agent,
    )
    .unwrap();
    assert_eq!(proposed["status"], "pending");
    let pending_rev = proposed["revision"].as_u64().unwrap();

    let rev_files = history(state, "global", "swap-fail")
        .join(pending_rev.to_string())
        .join("files");
    for i in 0..=MAX_FILES {
        fs::write(rev_files.join(format!("extra-{i}.txt")), "x").unwrap();
    }

    let err = approve(state, "swap-fail", "global").unwrap_err();
    assert!(err.to_string().contains("at most"));

    let (served_md, _, served_rev) = serving(state, "swap-fail", "global").unwrap();
    assert_eq!(served_rev, 1);
    assert_eq!(fs::read_to_string(&served_md).unwrap(), v1);

    let meta = read_json(&meta_path(state, "global", "swap-fail")).unwrap();
    assert_eq!(meta["revision"], 1);
    assert_eq!(meta["pending"]["revision"], pending_rev);

    let live_parent = live(state, "global", "swap-fail")
        .parent()
        .unwrap()
        .to_path_buf();
    let leftovers: Vec<_> = fs::read_dir(&live_parent)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n.contains(".staging-") || n.contains(".old-")
        })
        .collect();
    assert!(
        leftovers.is_empty(),
        "leftover staging/old dirs: {leftovers:?}"
    );
}

#[test]
fn approve_swaps_live_skill_without_leaving_staging_dirs() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let v1 = skill_md("swap-ok", "v1 body");
    revise(
        state,
        "swap-ok",
        "global",
        &changes(&[("SKILL.md", &v1)]),
        "init",
    )
    .unwrap();

    let v2 = skill_md("swap-ok", &"v2 line\n".repeat(30));
    let proposed = change(
        state,
        "swap-ok",
        "global",
        &changes(&[("SKILL.md", &v2)]),
        "rewrite",
        Origin::Agent,
    )
    .unwrap();
    assert_eq!(proposed["status"], "pending");

    let res = approve(state, "swap-ok", "global").unwrap();
    assert_eq!(res["status"], "approved");

    let (served_md, _, served_rev) = serving(state, "swap-ok", "global").unwrap();
    assert_eq!(served_rev, 2);
    assert_eq!(fs::read_to_string(&served_md).unwrap(), v2);

    let live_parent = live(state, "global", "swap-ok")
        .parent()
        .unwrap()
        .to_path_buf();
    let leftovers: Vec<_> = fs::read_dir(&live_parent)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n.contains(".staging-") || n.contains(".old-")
        })
        .collect();
    assert!(
        leftovers.is_empty(),
        "leftover staging/old dirs: {leftovers:?}"
    );
}

#[test]
fn serving_never_returns_none_during_concurrent_swaps() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().to_path_buf();
    let v1 = skill_md("swap-race", "v1 body");
    revise(
        &state,
        "swap-race",
        "global",
        &changes(&[("SKILL.md", &v1)]),
        "init",
    )
    .unwrap();

    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let done_w = done.clone();
    let state_w = state.clone();
    let writer = std::thread::spawn(move || {
        for i in 0..15 {
            let body = skill_md("swap-race", &format!("body {i}"));
            revise(
                &state_w,
                "swap-race",
                "global",
                &changes(&[("SKILL.md", &body)]),
                "update",
            )
            .unwrap();
        }
        done_w.store(true, std::sync::atomic::Ordering::Release);
    });

    let mut reads = 0usize;
    while !done.load(std::sync::atomic::Ordering::Acquire) || reads < 200 {
        let Some((_, scope, rev)) = serving(&state, "swap-race", "global") else {
            panic!("serving returned None on read {reads}");
        };
        assert_eq!(scope, "global");
        assert!(rev >= 1);
        reads += 1;
    }
    writer.join().unwrap();
}

#[test]
fn failed_commit_does_not_leave_live_meta_or_orphan_rev() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    fs::create_dir_all(root(state)).unwrap();
    // Blocking the scope folder as a regular file forces make_live_from to fail.
    fs::write(root(state).join("project-blocked"), "blocker").unwrap();

    let body = skill_md("commit-fail", "body");
    let _err = revise(
        state,
        "commit-fail",
        "blocked",
        &changes(&[("SKILL.md", &body)]),
        "init",
    )
    .unwrap_err();
    assert!(!history(state, "blocked", "commit-fail").join("1").exists());
}

#[test]
fn lint_checks_uppercase_md_extensions() {
    let dir = tempfile::tempdir().unwrap();
    let files = dir.path();
    fs::write(files.join("SKILL.md"), skill_md("upper-md", "body")).unwrap();
    fs::write(
        files.join("NOTES.MD"),
        "See [missing](references/nope.md).\n",
    )
    .unwrap();
    let err = lint(files).unwrap_err();
    assert!(
        err.to_string().contains("NOTES.MD"),
        "expected uppercase .MD broken link to fail lint: {err:#}"
    );
}

#[test]
fn curated_skill_validation_error_does_not_leak_orphan_rev_one() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let curated_root = state.join("curated-src");
    let curated_skill = curated_root.join("demo-curated");
    fs::create_dir_all(&curated_skill).unwrap();
    fs::write(
        curated_skill.join("SKILL.md"),
        skill_md("demo-curated", "original curated body"),
    )
    .unwrap();
    crate::skills::index(state, "general", &[curated_root]).unwrap();

    let bad_md = format!(
        "{}\nSee [broken](missing.md).\n",
        skill_md("demo-curated", "updated body")
    );
    let err = change_with_provenance(
        state,
        "demo-curated",
        "global",
        &changes(&[("SKILL.md", &bad_md)]),
        "try broken link",
        Origin::Agent,
        &Provenance::default(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("missing.md"), "{err:#}");
    let stem = crate::skills::file_stem("demo-curated");
    assert!(
        !history(state, "global", &stem).join("1").exists(),
        "validation error must not leave orphan rev-1"
    );
    assert!(
        !live(state, "global", &stem).exists(),
        "validation error must not create live folder"
    );
}

#[test]
fn w4b_skills_file_stem_crlf_query_and_dot_underscore_parity() {
    assert_ne!(
        crate::skills::file_stem("my-skill"),
        crate::skills::file_stem("my.skill"),
        "file_stem must not collide between my-skill and my.skill"
    );
    assert_eq!(
        md_links("See [a](docs/guide.md?v=1#top\r\n) and [b](ref.md\r)"),
        vec!["docs/guide.md", "ref.md"]
    );
    assert!(
        inside("_notes.md").is_err(),
        "inside() must reject leading underscore to match copy_skill"
    );
    assert!(
        inside(".hidden/a.md").is_err(),
        "inside() must reject leading dot to match copy_skill"
    );
}

#[test]
fn hyphenated_scope_and_skill_names_do_not_collide_in_agent_index() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();

    revise(
        state,
        "c",
        "a--b",
        &changes(&[("SKILL.md", &skill_md("c", "skill c in project a--b"))]),
        "add c in a--b",
    )
    .unwrap();
    revise(
        state,
        "b--c",
        "a",
        &changes(&[("SKILL.md", &skill_md("b--c", "skill b--c in project a"))]),
        "add b--c in a",
    )
    .unwrap();

    let map_path = crate::skills::dir(state).join(format!("{THEME}.json"));
    let read_map =
        || -> Map<String, Value> { serde_json::from_slice(&fs::read(&map_path).unwrap()).unwrap() };
    let map = read_map();
    assert_eq!(map.len(), 2, "agent.json keys collided: {map:?}");
    assert!(
        map.values()
            .any(|v| v["scope"] == "a--b" && v["name"] == "c"),
        "missing (a--b, c) in {map:?}"
    );
    assert!(
        map.values()
            .any(|v| v["scope"] == "a" && v["name"] == "b--c"),
        "missing (a, b--c) in {map:?}"
    );

    // Full rebuild must also keep both entries distinct.
    super::trials::reindex_locked(state).unwrap();
    let rebuilt = read_map();
    assert_eq!(
        rebuilt.len(),
        2,
        "rebuilt agent.json keys collided: {rebuilt:?}"
    );

    // Dropping one colliding pair must leave the other indexed and on disk.
    drop_version(state, "c", "a--b").unwrap();
    let after_drop = read_map();
    assert_eq!(
        after_drop.len(),
        1,
        "expected only (a, b--c) left: {after_drop:?}"
    );
    let remaining = after_drop.values().next().unwrap();
    assert_eq!(remaining["scope"], "a");
    assert_eq!(remaining["name"], "b--c");
    let docs_count = fs::read_dir(root(state).join(".docs"))
        .unwrap()
        .filter_map(Result::ok)
        .count();
    assert_eq!(docs_count, 1, "expected one markdown doc left in .docs");
}

#[test]
fn curated_skill_held_first_edit_keeps_curated_serving_and_supports_diff_reject() {
    let curated_cases = ["scripts", "rewrite", "unverified_session"];
    for reason in curated_cases {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        let name = format!("held-{reason}");
        let name = name.replace('_', "-");
        let curated_root = state.join("curated-src");
        let curated_skill = curated_root.join(&name);
        fs::create_dir_all(curated_skill.join("scripts")).unwrap();
        let base_md = format!(
            "{}1. Step 1.\n2. Step 2.\n3. Step 3.\n4. Step 4.\n5. Step 5.\n6. Step 6.\n",
            skill_md(&name, "Original curated skill.")
        );
        fs::write(curated_skill.join("SKILL.md"), &base_md).unwrap();
        fs::write(curated_skill.join("scripts/run.sh"), "echo old\n").unwrap();
        crate::skills::index(state, "general", &[curated_root]).unwrap();

        let (edit_changes, prov) = match reason {
            "scripts" => (
                changes(&[("scripts/run.sh", "echo new\n")]),
                Provenance::default(),
            ),
            "rewrite" => (
                changes(&[(
                    "SKILL.md",
                    &base_md
                        .replace("Step 1.", "One.")
                        .replace("Step 2.", "Two.")
                        .replace("Step 3.", "Three.")
                        .replace("Step 4.", "Four."),
                )]),
                Provenance::default(),
            ),
            "unverified_session" => {
                // Corrupt the taint file so the session review is `Unverified`.
                mark_session_untrusted(state, "other", "global", "WebFetch").unwrap();
                fs::write(root(state).join(TAINT_FILE), "not json").unwrap();
                (
                    changes(&[("SKILL.md", &base_md.replace("Step 1.", "Step 1, edited."))]),
                    Provenance {
                        session: Some("unverified-sess".into()),
                        ..Provenance::default()
                    },
                )
            }
            _ => unreachable!(),
        };

        let r = change_with_provenance(
            state,
            &name,
            "global",
            &edit_changes,
            "held first edit",
            Origin::Agent,
            &prov,
        )
        .unwrap();
        assert_eq!(r["status"], "pending", "{reason}: {r}");
        assert_eq!(r["review_reason"], reason, "{reason}: {r}");

        let stem = crate::skills::file_stem(&name);
        assert_eq!(
            serving(state, &name, "global"),
            None,
            "{reason}: curated skill must stay served while first edit is pending"
        );
        assert!(
            !live(state, "global", &stem).exists(),
            "{reason}: live directory must not exist for a held first edit"
        );
        let listed = list(state);
        let entry = listed.iter().find(|e| e["name"] == name).unwrap();
        assert_eq!(entry["dropped"], true, "{reason}: {entry}");

        let base_meta =
            read_json(&history(state, "global", &stem).join("1").join("meta.json")).unwrap();
        assert_eq!(base_meta["status"], "baseline", "{reason}: {base_meta}");

        let d = diff(state, &name, "global").unwrap();
        assert_eq!(d["revision"], 2, "{reason}: {d}");
        assert_eq!(d["base_revision"], Value::Null, "{reason}: {d}");
        let expected_file = if reason == "scripts" {
            "scripts/run.sh"
        } else {
            "SKILL.md"
        };
        let file_diff = d["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["file"] == expected_file)
            .unwrap();
        assert_eq!(file_diff["status"], "changed", "{reason}: {file_diff}");
        assert!(
            file_diff["lines"]
                .as_array()
                .unwrap()
                .iter()
                .any(|l| l["op"] == "-"),
            "{reason}: expected diff against curated baseline: {file_diff}"
        );

        let rej = reject(state, &name, "global").unwrap();
        assert_eq!(rej["status"], "rejected", "{reason}: {rej}");
        assert_eq!(
            serving(state, &name, "global"),
            None,
            "{reason}: curated skill must stay served after reject"
        );
        assert!(!live(state, "global", &stem).exists(), "{reason}");
        let listed_after = list(state);
        let entry_after = listed_after.iter().find(|e| e["name"] == name).unwrap();
        assert_eq!(entry_after["dropped"], true, "{reason}: {entry_after}");
        assert!(pending(state).is_empty(), "{reason}");
    }
}

#[test]
fn curated_skill_held_first_edit_approve_promotes_and_indexes_with_trial() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let curated_root = state.join("curated-src");
    let curated_skill = curated_root.join("curated-approve");
    fs::create_dir_all(&curated_skill).unwrap();
    let base_md = format!(
        "{}1. Step 1.\n2. Step 2.\n3. Step 3.\n4. Step 4.\n5. Step 5.\n6. Step 6.\n",
        skill_md("curated-approve", "Original curated description.")
    );
    let updated_md = base_md
        .replace(
            "Original curated description.",
            "Approved agent description.",
        )
        .replace("Step 1.", "One.")
        .replace("Step 2.", "Two.")
        .replace("Step 3.", "Three.")
        .replace("Step 4.", "Four.");
    fs::write(curated_skill.join("SKILL.md"), &base_md).unwrap();
    crate::skills::index(state, "general", &[curated_root]).unwrap();

    let r = change(
        state,
        "curated-approve",
        "global",
        &changes(&[("SKILL.md", &updated_md)]),
        "rewrite curated skill",
        Origin::Agent,
    )
    .unwrap();
    assert_eq!(r["status"], "pending", "{r}");
    assert_eq!(r["revision"], 2, "{r}");
    assert_eq!(serving(state, "curated-approve", "global"), None);
    assert!(
        !crate::skills::dir(state)
            .join(format!("{THEME}.db"))
            .is_file(),
        "agent.db must not be written while first edit is pending"
    );

    let approved = approve(state, "curated-approve", "global").unwrap();
    assert_eq!(approved["status"], "approved", "{approved}");
    let (served_md, scope, rev) = serving(state, "curated-approve", "global").unwrap();
    assert_eq!(scope, "global");
    assert_eq!(rev, 2);
    assert_eq!(fs::read_to_string(&served_md).unwrap(), updated_md);

    let active_trials = trials(state);
    assert_eq!(active_trials.len(), 1, "{active_trials:?}");
    assert_eq!(active_trials[0]["revision"], 2);
    assert_eq!(active_trials[0]["previous"], 1);

    let db_path = crate::skills::dir(state).join(format!("{THEME}.db"));
    assert!(db_path.is_file(), "agent.db must index approved skill");
    let map_path = crate::skills::dir(state).join(format!("{THEME}.json"));
    let map: Map<String, Value> = serde_json::from_slice(&fs::read(&map_path).unwrap()).unwrap();
    assert!(
        map.values().any(|v| {
            v["name"] == "curated-approve"
                && v["scope"] == "global"
                && v["description"] == "Approved agent description."
        }),
        "agent.json missing approved skill: {map:?}"
    );
}

#[test]
fn curated_skill_held_first_edit_refuses_approve_after_concurrent_revise() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let curated_root = state.join("curated-src");
    let curated_skill = curated_root.join("curated-race");
    fs::create_dir_all(curated_skill.join("scripts")).unwrap();
    let base_md = skill_md("curated-race", "Original curated skill.");
    fs::write(curated_skill.join("SKILL.md"), &base_md).unwrap();
    fs::write(curated_skill.join("scripts/run.sh"), "echo old\n").unwrap();
    crate::skills::index(state, "general", &[curated_root]).unwrap();

    let r = change(
        state,
        "curated-race",
        "global",
        &changes(&[("scripts/run.sh", "echo new\n")]),
        "propose script edit",
        Origin::Agent,
    )
    .unwrap();
    assert_eq!(r["status"], "pending", "{r}");

    let user_md = skill_md("curated-race", "User changed it first.");
    let revised = revise(
        state,
        "curated-race",
        "global",
        &changes(&[("SKILL.md", &user_md)]),
        "user edit",
    )
    .unwrap();
    assert_eq!(revised["status"], "live", "{revised}");

    let err = approve(state, "curated-race", "global").unwrap_err();
    assert!(err.to_string().contains("changed since"), "{err}");
    let (served_md, _, _) = serving(state, "curated-race", "global").unwrap();
    assert_eq!(fs::read_to_string(&served_md).unwrap(), user_md);
}

fn link_dir(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).expect("create directory symlink");
    #[cfg(windows)]
    {
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .status()
            .expect("create windows directory junction");
        assert!(status.success(), "mklink /J failed: {status}");
    }
}

fn unlink_dir(link: &Path) {
    #[cfg(unix)]
    let _ = fs::remove_file(link);
    #[cfg(windows)]
    let _ = fs::remove_dir(link);
}

#[test]
fn serving_rejects_linked_live_skill_dir_and_skill_md() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let body = skill_md("link-serve", "Served skill.");
    revise(
        state,
        "link-serve",
        "global",
        &changes(&[("SKILL.md", &body)]),
        "init",
    )
    .unwrap();
    assert!(serving(state, "link-serve", "proj").is_some());

    let live_dir = live(state, "global", "link-serve");
    let outside = state.join("outside-live");
    fs::rename(&live_dir, &outside).unwrap();
    link_dir(&outside, &live_dir);
    assert!(
        serving(state, "link-serve", "proj").is_none(),
        "serving() must refuse a symlinked/junctioned live skill directory"
    );
    unlink_dir(&live_dir);
    fs::rename(&outside, &live_dir).unwrap();

    // Also test a symlinked SKILL.md directly when the OS allows file symlinks.
    let outside_md = state.join("outside-SKILL.md");
    fs::write(&outside_md, &body).unwrap();
    let md_path = live_dir.join("SKILL.md");
    fs::remove_file(&md_path).unwrap();
    #[cfg(unix)]
    let file_linked = std::os::unix::fs::symlink(&outside_md, &md_path).is_ok();
    #[cfg(windows)]
    let file_linked = std::os::windows::fs::symlink_file(&outside_md, &md_path).is_ok();
    if file_linked {
        assert!(
            serving(state, "link-serve", "proj").is_none(),
            "serving() must refuse a symlinked SKILL.md"
        );
    }
}

#[test]
fn copy_skill_rejects_linked_root_and_child_dir() {
    let dir = tempfile::tempdir().unwrap();
    let real_src = dir.path().join("real-src");
    fs::create_dir_all(&real_src).unwrap();
    fs::write(real_src.join("SKILL.md"), skill_md("copy-link", "Body.")).unwrap();

    let root_link = dir.path().join("root-link");
    link_dir(&real_src, &root_link);
    let err = copy_skill(&root_link, &dir.path().join("dst-root")).unwrap_err();
    assert!(
        err.to_string().contains("symlinks/reparse points"),
        "expected no_links error for linked root: {err:#}"
    );
    unlink_dir(&root_link);

    let outside = dir.path().join("outside-refs");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("secret.md"), "secret").unwrap();
    let child_link = real_src.join("references");
    link_dir(&outside, &child_link);
    let dst_child = dir.path().join("dst-child");
    let err = copy_skill(&real_src, &dst_child).unwrap_err();
    assert!(
        err.to_string().contains("symlinks/reparse points"),
        "expected no_links error for linked child dir: {err:#}"
    );
    assert!(!dst_child.join("references").join("secret.md").exists());
    unlink_dir(&child_link);
}

#[test]
fn diff_and_make_live_from_reject_linked_paths() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let body = skill_md("link-diff", "Body.");
    revise(
        state,
        "link-diff",
        "global",
        &changes(&[("SKILL.md", &body), ("scripts/run.sh", "echo v1\n")]),
        "init",
    )
    .unwrap();
    let pending_res = change(
        state,
        "link-diff",
        "global",
        &changes(&[("scripts/run.sh", "echo v2\n")]),
        "update script",
        Origin::Agent,
    )
    .unwrap();
    assert_eq!(pending_res["status"], "pending", "{pending_res}");

    // Replace pending revision's `files` folder with a symlink/junction.
    let pending_files = history(state, "global", "link-diff")
        .join("2")
        .join("files");
    let moved_files = state.join("moved-pending-files");
    fs::rename(&pending_files, &moved_files).unwrap();
    link_dir(&moved_files, &pending_files);
    let err = diff(state, "link-diff", "global").unwrap_err();
    assert!(
        err.to_string().contains("symlinks/reparse points"),
        "expected diff() no_links error: {err:#}"
    );
    unlink_dir(&pending_files);
    fs::rename(&moved_files, &pending_files).unwrap();

    // Replace live target folder with a symlink/junction; revise() -> make_live_from() must refuse it.
    let live_dir = live(state, "global", "link-diff");
    let outside_live = state.join("outside-target");
    fs::rename(&live_dir, &outside_live).unwrap();
    link_dir(&outside_live, &live_dir);
    let err = revise(
        state,
        "link-diff",
        "global",
        &changes(&[("SKILL.md", &skill_md("link-diff", "Updated."))]),
        "blocked update",
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("symlinks/reparse points"),
        "expected make_live_from() no_links error: {err:#}"
    );
    assert_eq!(
        fs::read_to_string(outside_live.join("SKILL.md")).unwrap(),
        body
    );
    unlink_dir(&live_dir);
}

#[test]
fn taint_eviction_watermark_persists_holds_edits_and_expires_after_ttl() {
    let t = tempfile::tempdir().unwrap();
    let s = t.path();
    let base = format!(
        "{}1. Run `cargo test`.\n2. Keep output short.\n",
        skill_md("watermark", "Check eviction watermark.")
    );
    revise(
        s,
        "watermark",
        "alpha",
        &changes(&[("SKILL.md", &base)]),
        "initial",
    )
    .unwrap();

    // Non-evicted store leaves watermark at 0, so absent sessions stay clean even at low timestamps.
    mark_session_untrusted_at(s, "early-tainted", "alpha", "WebFetch", 1_000).unwrap();
    let raw = read_json(&root(s).join(TAINT_FILE)).unwrap();
    assert_eq!(raw["evicted_through_unix"].as_u64(), Some(0));
    assert!(session_review(s, Some("clean-sess"), 1_500).is_none());

    // Evicting a recent tainted session persists its timestamp and holds its small prose edit.
    let now = footnote_core::now_secs();
    let t0 = now.saturating_sub(MAX_TAINTED_SESSIONS as u64 + 10);
    mark_session_untrusted_at(s, "evicted-sess", "alpha", "WebFetch", t0).unwrap();
    for i in 0..MAX_TAINTED_SESSIONS {
        mark_session_untrusted_at(
            s,
            &format!("newer-{i}"),
            "alpha",
            "WebSearch",
            t0 + 1 + i as u64,
        )
        .unwrap();
    }
    let after_evict = read_json(&root(s).join(TAINT_FILE)).unwrap();
    assert_eq!(after_evict["evicted_through_unix"].as_u64(), Some(t0));
    // Updating an existing entry without another eviction preserves the persisted watermark.
    mark_session_untrusted_at(s, "newer-0", "alpha", "curl", now).unwrap();
    let after_update = read_json(&root(s).join(TAINT_FILE)).unwrap();
    assert_eq!(after_update["evicted_through_unix"].as_u64(), Some(t0));

    let held = change_with_provenance(
        s,
        "watermark",
        "alpha",
        &changes(&[(
            "SKILL.md",
            &base.replace("cargo test", "cargo test --locked"),
        )]),
        "small prose edit from evicted session",
        Origin::Agent,
        &Provenance {
            session: Some("evicted-sess".into()),
            ..Provenance::default()
        },
    )
    .unwrap();
    assert_eq!(held["status"], "pending", "{held}");
    assert_eq!(held["review_reason"], "unverified_session");

    // Once the watermark ages past TAINT_TTL_SECS, absent sessions are clean again and new writes clear it.
    let expired = t0 + TAINT_TTL_SECS + 1;
    assert!(session_review(s, Some("evicted-sess"), expired).is_none());
    mark_session_untrusted_at(s, "after-ttl", "alpha", "WebFetch", expired + 5).unwrap();
    let cleared = read_json(&root(s).join(TAINT_FILE)).unwrap();
    assert_eq!(cleared["evicted_through_unix"].as_u64(), Some(0));
    assert!(session_review(s, Some("evicted-sess"), expired + 5).is_none());
}

#[test]
fn taint_store_loads_legacy_json_without_evicted_through_unix() {
    let t = tempfile::tempdir().unwrap();
    let s = t.path();
    // Seed the lock file via a normal write, then overwrite with pre-#1058 JSON lacking `evicted_through_unix`.
    mark_session_untrusted_at(s, "seed", "alpha", "WebFetch", 1_000).unwrap();
    let legacy = json!({
        "sessions": {
            "legacy-tainted": {
                "source": "WebFetch",
                "scope": "alpha",
                "at_unix": 1_000,
                "seq": 1
            }
        }
    });
    fs::write(
        root(s).join(TAINT_FILE),
        serde_json::to_vec_pretty(&legacy).unwrap(),
    )
    .unwrap();

    assert_eq!(
        session_review(s, Some("legacy-tainted"), 1_500),
        Some(SessionReview::Untrusted("WebFetch".into()))
    );
    assert!(session_review(s, Some("clean-sess"), 1_500).is_none());

    mark_session_untrusted_at(s, "second-tainted", "alpha", "curl", 1_600).unwrap();
    let upgraded = read_json(&root(s).join(TAINT_FILE)).unwrap();
    assert_eq!(upgraded["evicted_through_unix"].as_u64(), Some(0));
    assert!(upgraded["sessions"]["legacy-tainted"].is_object());
    assert!(upgraded["sessions"]["second-tainted"].is_object());
}

#[test]
fn diff_rejects_files_exceeding_bounded_read_limit() {
    let t = tempfile::tempdir().unwrap();
    let s = t.path();
    let body = skill_md("bounded-diff", "Check bounded diff reads.");
    revise(
        s,
        "bounded-diff",
        "global",
        &changes(&[("SKILL.md", &body), ("scripts/run.sh", "echo v1\n")]),
        "init",
    )
    .unwrap();
    let pending_res = change(
        s,
        "bounded-diff",
        "global",
        &changes(&[("scripts/run.sh", "echo v2\n")]),
        "update script",
        Origin::Agent,
    )
    .unwrap();
    assert_eq!(pending_res["status"], "pending", "{pending_res}");

    let hist = history(s, "global", "bounded-diff");
    let before_file = hist.join("1").join("files").join("scripts").join("run.sh");
    let after_file = hist.join("2").join("files").join("scripts").join("run.sh");

    // Oversized pending ("after") file is rejected without reading it into memory.
    fs::File::create(&after_file)
        .unwrap()
        .set_len(footnote_core::MAX_FILE + 1)
        .unwrap();
    let err = diff(s, "bounded-diff", "global").unwrap_err();
    assert!(
        err.to_string().contains("exceeds 16 MiB"),
        "expected bounded_read size rejection for after file: {err:#}"
    );
    // `pending()` degrades safely instead of OOMing or panicking.
    let pend = pending(s);
    assert_eq!(pend.len(), 1);
    assert!(pend[0]["diff"].is_null());

    // Restore after file and test oversized base ("before") file rejection.
    fs::write(&after_file, "echo v2\n").unwrap();
    fs::File::create(&before_file)
        .unwrap()
        .set_len(footnote_core::MAX_FILE + 1)
        .unwrap();
    let err = diff(s, "bounded-diff", "global").unwrap_err();
    assert!(
        err.to_string().contains("exceeds 16 MiB"),
        "expected bounded_read size rejection for before file: {err:#}"
    );
}
