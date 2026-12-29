//! Skill trial tracking, outcome tallies, listing, serving, and theme reindexing.
use anyhow::{Context, Result, ensure};
use serde_json::{Map, Value, json};
use std::fs;
use std::path::{Path, PathBuf};

use super::review::restore_locked;
use super::{
    SKILL_LOCK, THEME, history, lock_skill, read_json, root, scope_dir, sha256, write_json,
};

/// A trial for revision `n` against the revision it replaced, when `on` and there was one; else none.
pub(super) fn trial(on: bool, n: u64, previous: &Value) -> Value {
    if on && previous.is_u64() {
        json!({"revision": n, "previous": previous})
    } else {
        Value::Null
    }
}

/// Suggestions, reads, script runs and script failures in a set of outcome rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Tally {
    suggested: u64,
    read: u64,
    runs: u64,
    failures: u64,
}

impl Tally {
    fn of<'a>(rows: impl IntoIterator<Item = &'a crate::skill_outcomes::OutcomeRow>) -> Self {
        let mut t = Self::default();
        for r in rows {
            match r.event.as_str() {
                "suggested" => t.suggested += 1,
                "read" => t.read += 1,
                "run" => {
                    t.runs += 1;
                    t.failures += u64::from(r.ok == Some(false));
                }
                _ => {}
            }
        }
        t
    }
    fn read_rate(self) -> f64 {
        if self.suggested == 0 {
            0.0
        } else {
            self.read as f64 / self.suggested as f64
        }
    }
    fn failure_rate(self) -> f64 {
        if self.runs == 0 {
            0.0
        } else {
            self.failures as f64 / self.runs as f64
        }
    }
    fn json(self) -> Value {
        json!({"suggested": self.suggested, "read": self.read, "runs": self.runs, "failures": self.failures})
    }
}

/// The rows of the last `uses` suggestions among `rows` (oldest first), with what followed each.
pub(super) fn last_uses(
    rows: Vec<&crate::skill_outcomes::OutcomeRow>,
    uses: u64,
) -> Vec<&crate::skill_outcomes::OutcomeRow> {
    let starts: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, r)| r.event == "suggested")
        .map(|(i, _)| i)
        .collect();
    let from = starts
        .len()
        .checked_sub(uses as usize)
        .map_or(0, |skip| starts[skip]);
    rows.into_iter().skip(from).collect()
}

/// Ends each trial whose revision was suggested `uses` times (#447). It compares those suggestions with the last `uses` of
/// the revision it replaced (of the curated skill when that was the copy) and rolls back, as a new revision, when the
/// agent's revision fails scripts more often or is read less than half as often. Returns what it decided. With so few
/// uses this is a guardrail against clear regressions, not a statistical test.
#[cfg(test)]
pub fn end_trials(state: &Path, uses: u64) -> Result<Vec<Value>> {
    let on_trial: Vec<Value> = all(state)
        .into_iter()
        .filter(|m| m["trial"].is_object())
        .collect();
    if on_trial.is_empty() {
        return Ok(vec![]);
    }
    let rows = crate::skill_outcomes::load_rows(state);
    end_trials_inner(state, uses, on_trial, &rows)
}

pub(crate) fn end_trials_with_rows(
    state: &Path,
    uses: u64,
    rows: &[crate::skill_outcomes::OutcomeRow],
) -> Result<Vec<Value>> {
    let on_trial: Vec<Value> = all(state)
        .into_iter()
        .filter(|m| m["trial"].is_object())
        .collect();
    if on_trial.is_empty() {
        return Ok(vec![]);
    }
    end_trials_inner(state, uses, on_trial, rows)
}

pub(super) fn end_trials_inner(
    state: &Path,
    uses: u64,
    on_trial: Vec<Value>,
    rows: &[crate::skill_outcomes::OutcomeRow],
) -> Result<Vec<Value>> {
    let mut decided = vec![];
    for m in on_trial {
        let (Some(name), Some(scope)) = (m["name"].as_str(), m["scope"].as_str()) else {
            continue;
        };
        let (Some(n), Some(prev)) = (
            m["trial"]["revision"].as_u64(),
            m["trial"]["previous"].as_u64(),
        ) else {
            continue;
        };
        let stem = crate::skills::file_stem(name);
        let (sdir, resolved_stem) = resolve_skill_dir(state, name, scope);
        let canonical_hist = history(state, scope, &stem);
        let hist = root(state)
            .join(".history")
            .join(&sdir)
            .join(&resolved_stem);
        let is_legacy = hist != canonical_hist;
        let meta_file = hist.join("skill.json");
        let live_dir = root(state).join(&sdir).join(&resolved_stem);
        let mine = |r: &&crate::skill_outcomes::OutcomeRow| {
            r.skill == name && (scope == "global" || r.project == scope)
        };
        let new: Vec<&crate::skill_outcomes::OutcomeRow> = rows
            .iter()
            .filter(mine)
            .filter(|r| r.rev == Some(n) && r.scope.as_deref() == Some(scope))
            .collect();
        let tried = Tally::of(new.iter().copied());
        if tried.suggested < uses {
            continue;
        }
        // The copy of a curated skill was never served on its own: its baseline is the curated skill.
        let copy = read_json(&hist.join(prev.to_string()).join("meta.json"))
            .and_then(|r| {
                r["reason"]
                    .as_str()
                    .map(|s| s.starts_with("copied from the curated skill"))
            })
            .unwrap_or(false);
        let base_rows: Vec<&crate::skill_outcomes::OutcomeRow> = rows
            .iter()
            .filter(mine)
            .filter(|r| {
                if copy {
                    r.rev.is_none()
                } else {
                    r.rev == Some(prev) && r.scope.as_deref() == Some(scope)
                }
            })
            .collect();
        let base = Tally::of(last_uses(base_rows, uses));
        let worse = base.suggested > 0
            && (tried.failure_rate() > base.failure_rate()
                || tried.read_rate() < base.read_rate() / 2.0);
        let verdict = if base.suggested == 0 {
            "kept, no baseline"
        } else if worse {
            "rolled back"
        } else {
            "kept"
        };
        let result = json!({"verdict": verdict, "uses": uses, "revision": tried.json(), "previous": base.json()});
        // Decide and write under the skill's lock, and only if the trial is still the one judged: a change, restore or
        // drop since the snapshot above ended it, and a rollback then would undo that newer work.
        let _lock = lock_skill(state, scope, &stem)?;
        let _legacy_lock = if is_legacy {
            Some(lock_hist(&hist)?)
        } else {
            None
        };
        let still_on_trial = (!is_legacy
            || (resolve_skill_dir(state, name, scope) == (sdir, resolved_stem)
                && verified_front_matter(&live_dir.join("SKILL.md"), name).is_some()))
            && read_json(&meta_file).is_some_and(|cur| {
                cur["name"].as_str() == Some(name)
                    && cur["scope"].as_str() == Some(scope)
                    && cur["trial"]["revision"] == n
                    && cur["trial"]["previous"] == prev
            });
        if !still_on_trial {
            continue;
        }
        let rev_meta = hist.join(n.to_string()).join("meta.json");
        if let Some(mut r) = read_json(&rev_meta) {
            r["trial"] = result.clone();
            write_json(&rev_meta, &r)?;
        }
        if worse {
            let reason = format!("rolled back revision {n} after its trial");
            if is_legacy {
                restore_legacy_locked(state, name, scope, &hist, &live_dir, prev, &reason)?;
            } else {
                restore_locked(state, name, scope, &stem, prev, &reason)?;
            }
        } else if let Some(mut meta) = read_json(&meta_file) {
            meta["trial"] = Value::Null;
            write_json(&meta_file, &meta)?;
        }
        decided.push(json!({"name": name, "scope": scope, "trial": result}));
    }
    Ok(decided)
}

/// Trials in progress: skill, scope, the revision on trial and the one it replaced.
pub fn trials(state: &Path) -> Vec<Value> {
    all(state)
        .into_iter()
        .filter(|m| m["trial"].is_object())
        .map(|m| json!({"name": m["name"], "scope": m["scope"], "revision": m["trial"]["revision"], "previous": m["trial"]["previous"]}))
        .collect()
}

/// Every agent skill's `skill.json`.
pub(super) fn all(state: &Path) -> Vec<Value> {
    let mut out = vec![];
    for scope in fs::read_dir(root(state).join(".history"))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
    {
        for skill in fs::read_dir(scope.path())
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
        {
            if let Some(m) = read_json(&skill.path().join("skill.json")) {
                out.push(m);
            }
        }
    }
    out.sort_by(|a, b| {
        (a["name"].as_str(), a["scope"].as_str()).cmp(&(b["name"].as_str(), b["scope"].as_str()))
    });
    out
}

/// [`sha256`] of a curated `SKILL.md`, cached while the file is unchanged: every scope's copy shares one base.
fn base_hash(md: &Path) -> String {
    if footnote_core::no_links(md).is_err() {
        return String::new();
    }
    footnote_core::stamped::get_or_load(md, |watch| {
        watch.path(md);
        sha256(md).context("unreadable skill")
    })
    .map(|hash| (*hash).clone())
    .unwrap_or_default()
}

/// The agent skills, with `behind` when the curated skill changed since it was copied.
pub fn list(state: &Path) -> Vec<Value> {
    all(state)
        .into_iter()
        .map(|m| {
            let behind = m["base_path"].as_str().is_some_and(|folder| {
                let now = base_hash(&Path::new(folder).join("SKILL.md"));
                m["base"]
                    .as_str()
                    .and_then(|b| b.rsplit_once('@'))
                    .is_none_or(|(_, hash)| hash != now)
            });
            json!({
                "name": m["name"], "scope": m["scope"], "revision": m["revision"],
                "dropped": m["dropped"], "behind": behind
            })
        })
        .collect()
}

/// The agent version served for `name` in `project`: the project's, else the one for every project, as its `SKILL.md`,
/// scope and live revision.
pub fn serving(state: &Path, name: &str, project: &str) -> Option<(PathBuf, String, u64)> {
    [project, "global"].into_iter().find_map(|scope| {
        let (sdir, stem) = resolve_skill_dir(state, name, scope);
        let meta_file = root(state)
            .join(".history")
            .join(&sdir)
            .join(&stem)
            .join("skill.json");
        let md = root(state).join(&sdir).join(&stem).join("SKILL.md");
        let found = footnote_core::stamped::get_or_load(&meta_file, |watch| {
            watch.path(&meta_file);
            watch.path(&md);
            served(state, scope, &stem, &meta_file, &md)
        })
        .ok()?;
        let (served_name, rev) = found.as_ref().as_ref()?;
        // Walked on every call: an ancestor turned into a link keeps both stamps, and the agent opens `md`.
        (served_name == name
            && footnote_core::no_links(&meta_file).is_ok()
            && footnote_core::no_links(&md).is_ok())
        .then(|| (md, scope.to_string(), *rev))
    })
}

/// The name and live revision `scope` serves, `None` when it serves none. An error is not cached.
fn served(
    state: &Path,
    scope: &str,
    stem: &str,
    meta_file: &Path,
    md: &Path,
) -> Result<Option<(String, u64)>> {
    footnote_core::no_links(meta_file)?;
    if !meta_file.is_file() {
        return Ok(None);
    }
    let lock_path = meta_file
        .parent()
        .map_or_else(|| history(state, scope, stem), Path::to_path_buf)
        .join(SKILL_LOCK);
    let _lock = footnote_core::no_links(&lock_path)
        .ok()
        .and_then(|()| footnote_core::state::open_regular_read(&lock_path).ok())
        .and_then(|f| {
            f.lock_shared()
                .ok()
                .map(|()| footnote_core::state::FileUnlockGuard(f))
        });
    footnote_core::no_links(md)?;
    let meta = read_json(meta_file).context("unreadable skill.json")?;
    let (Some(rev), Some(name)) = (meta["revision"].as_u64(), meta["name"].as_str()) else {
        return Ok(None);
    };
    let scope_ok = meta["scope"].as_str() == Some(scope);
    let is_live = scope_ok
        && meta["dropped"] == false
        && fs::symlink_metadata(md).is_ok_and(|m| m.is_file())
        && verified_front_matter(md, name).is_some();
    Ok(is_live.then(|| (name.to_string(), rev)))
}

fn verified_front_matter(md: &Path, name: &str) -> Option<(String, String)> {
    footnote_core::bounded_read(md)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .as_deref()
        .and_then(crate::skills::front_matter)
        .filter(|(fm_name, _)| fm_name == name)
}

fn lock_hist(hist: &Path) -> Result<footnote_core::state::FileUnlockGuard> {
    footnote_core::no_links(hist)?;
    let lock_path = hist.join(SKILL_LOCK);
    let file = footnote_core::state::open_lock_file(&lock_path)?;
    file.lock()?;
    let guard = footnote_core::state::FileUnlockGuard(file);
    footnote_core::no_links(&lock_path)?;
    Ok(guard)
}

/// Rolls back a legacy unhashed skill in place while the caller holds its locks.
fn restore_legacy_locked(
    state: &Path,
    name: &str,
    scope: &str,
    hist: &Path,
    live_dir: &Path,
    n: u64,
    reason: &str,
) -> Result<()> {
    let meta_file = hist.join("skill.json");
    let mut meta = read_json(&meta_file)
        .with_context(|| format!("no agent version of `{name}` for scope {scope}"))?;
    ensure!(
        verified_front_matter(&live_dir.join("SKILL.md"), name).is_some(),
        "live SKILL.md identity mismatch for `{name}` in scope {scope}"
    );
    let files = hist.join(n.to_string()).join("files");
    ensure!(files.is_dir(), "`{name}` has no revision {n}");
    super::ensure_room(state, Some(&meta))?;
    let made = super::next_revision(hist);
    let rev = hist.join(made.to_string());
    let rev_files = rev.join("files");
    if let Err(e) = super::lint::stage_and_validate(
        name,
        Some(&files),
        &Map::new(),
        super::Origin::User,
        &rev_files,
    ) {
        let _ = fs::remove_dir_all(&rev);
        return Err(e);
    }
    let at = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();
    let rev_meta = json!({
        "revision": made,
        "at": at,
        "reason": reason,
        "by": "user",
        "status": "live",
        "changed": [],
    });
    if let Err(e) = super::lint::make_live_from(&rev_files, live_dir) {
        let _ = fs::remove_dir_all(&rev);
        return Err(e);
    }
    write_json(&rev.join("meta.json"), &rev_meta)?;
    meta["revision"] = made.into();
    meta["dropped"] = false.into();
    meta["trial"] = Value::Null;
    write_json(&meta_file, &meta)?;
    super::prune_revisions(hist, &meta);
    reindex_skill(state, name, scope, true)?;
    Ok(())
}

fn legacy_scope_dir(scope: &str) -> String {
    if scope == "global" {
        "global".into()
    } else {
        format!("project-{}", crate::skills::legacy_file_stem(scope))
    }
}

fn meta_matches(meta_file: &Path, name: &str, scope: &str) -> bool {
    read_json(meta_file)
        .is_some_and(|m| m["name"].as_str() == Some(name) && m["scope"].as_str() == Some(scope))
}

/// Resolves `(scope_dir, stem)` for an existing agent skill, checking the current hashed layout
/// first and falling back to legacy unhashed name/scope folders only when `skill.json` confirms
/// both `name` and `scope` match (so case-insensitive collisions never silently swap skills).
fn resolve_skill_dir(state: &Path, name: &str, scope: &str) -> (String, String) {
    let cur_scope = scope_dir(scope);
    let cur_stem = crate::skills::file_stem(name);
    let hist_root = root(state).join(".history");
    let cur_meta = hist_root
        .join(&cur_scope)
        .join(&cur_stem)
        .join("skill.json");
    if cur_meta.exists() && meta_matches(&cur_meta, name, scope) {
        return (cur_scope, cur_stem);
    }
    let scope_parent = hist_root.join(&cur_scope);
    if scope_parent.is_dir() {
        let resolved = crate::skills::resolve_existing_dir(&scope_parent, name, |dir| {
            meta_matches(&dir.join("skill.json"), name, scope)
        });
        if resolved != scope_parent.join(&cur_stem)
            && let Some(stem) = resolved.file_name().and_then(|n| n.to_str())
        {
            return (cur_scope, stem.to_string());
        }
    }
    let leg_scope = legacy_scope_dir(scope);
    if leg_scope != cur_scope {
        let leg_parent = hist_root.join(&leg_scope);
        if leg_parent.is_dir() {
            let resolved = crate::skills::resolve_existing_dir(&leg_parent, name, |dir| {
                meta_matches(&dir.join("skill.json"), name, scope)
            });
            let resolved_meta = resolved.join("skill.json");
            if resolved_meta.exists()
                && meta_matches(&resolved_meta, name, scope)
                && let Some(stem) = resolved.file_name().and_then(|n| n.to_str())
            {
                return (leg_scope, stem.to_string());
            }
        }
    }
    (cur_scope, cur_stem)
}

/// Encodes `(scope_dir, stem)` unambiguously so hyphenated scopes and skill names cannot collide.
pub(super) fn doc_key(scope: &str, stem: &str) -> String {
    let scope_name = scope_dir(scope);
    format!("{}--{}--{}", scope_name.len(), scope_name, stem)
}

/// Updates a single skill in the `agent` index incrementally when possible, falling back to a full rebuild
/// when the index does not exist yet or the skill's front matter cannot be read.
pub(super) fn reindex_skill(state: &Path, name: &str, scope: &str, is_live: bool) -> Result<()> {
    let dir = root(state);
    footnote_core::state::ensure_private_dir(&dir)?;
    let lock_path = dir.join(".reindex.lock");
    let lock = footnote_core::state::open_lock_file(&lock_path)?;
    lock.lock()?;
    let _guard = footnote_core::state::FileUnlockGuard(lock);
    footnote_core::no_links(&lock_path)?;
    let stem = crate::skills::file_stem(name);
    let key = doc_key(scope, &stem);
    let docs = dir.join(".docs");
    let done = if is_live {
        let (sdir, resolved_stem) = resolve_skill_dir(state, name, scope);
        let md = dir.join(&sdir).join(&resolved_stem).join("SKILL.md");
        match verified_front_matter(&md, name) {
            Some((_, desc)) => {
                let entry = json!({"name": name, "path": md, "description": desc, "scope": scope});
                crate::skills::upsert_theme_doc(state, THEME, &docs, &key, &entry)?
            }
            None => crate::skills::remove_theme_doc(state, THEME, &docs, &key)?,
        }
    } else {
        crate::skills::remove_theme_doc(state, THEME, &docs, &key)?
    };
    if !done {
        reindex_locked(state)?;
    }
    Ok(())
}

pub(super) fn reindex_locked(state: &Path) -> Result<()> {
    crate::skills::clear_index(state, THEME)?;
    let mut found = Map::new();
    for m in all(state).into_iter().filter(|m| m["dropped"] == false) {
        let (Some(name), Some(scope)) = (m["name"].as_str(), m["scope"].as_str()) else {
            continue;
        };
        let (sdir, resolved_stem) = resolve_skill_dir(state, name, scope);
        let md = root(state)
            .join(&sdir)
            .join(&resolved_stem)
            .join("SKILL.md");
        let Some((_, desc)) = verified_front_matter(&md, name) else {
            continue;
        };
        let key = doc_key(scope, &crate::skills::file_stem(name));
        found.insert(
            key,
            json!({"name": name, "path": md, "description": desc, "scope": scope}),
        );
    }
    ensure!(
        found.len() <= crate::skills::MAX_SKILLS,
        "the agent layer holds at most {} live skills: drop some first",
        crate::skills::MAX_SKILLS
    );
    let docs = root(state).join(".docs");
    if found.is_empty() {
        if docs.exists() {
            fs::remove_dir_all(&docs)?;
        }
        return Ok(());
    }
    crate::skills::write_theme(state, THEME, &docs, &found)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reindex_and_serving_resolve_legacy_uppercase_skill_and_scope_without_collision() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let agent_root = root(state);

        // Legacy unhashed layout for skill "Deploy" in scope "Footnote".
        let legacy_hist = agent_root
            .join(".history")
            .join("project-Footnote")
            .join("Deploy");
        let legacy_live = agent_root.join("project-Footnote").join("Deploy");
        fs::create_dir_all(&legacy_hist).unwrap();
        fs::create_dir_all(&legacy_live).unwrap();
        write_json(
            &legacy_hist.join("skill.json"),
            &json!({"name": "Deploy", "scope": "Footnote", "revision": 1, "dropped": false}),
        )
        .unwrap();
        fs::write(
            legacy_live.join("SKILL.md"),
            "---\nname: Deploy\ndescription: Legacy uppercase deploy skill.\n---\nbody\n",
        )
        .unwrap();

        // Confirm legacy path differs from the hashed layout.
        assert_ne!(legacy_scope_dir("Footnote"), scope_dir("Footnote"));
        assert_ne!(
            crate::skills::legacy_file_stem("Deploy"),
            crate::skills::file_stem("Deploy")
        );

        // Full rebuild finds the legacy skill and indexes it under the canonical hashed doc_key.
        reindex_locked(state).unwrap();
        let expected_key = doc_key("Footnote", &crate::skills::file_stem("Deploy"));
        let map: Map<String, Value> = serde_json::from_slice(
            &fs::read(crate::skills::dir(state).join("agent.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(map.len(), 1);
        assert_eq!(map[&expected_key]["name"], "Deploy");
        assert_eq!(map[&expected_key]["scope"], "Footnote");
        assert_eq!(
            map[&expected_key]["path"],
            json!(legacy_live.join("SKILL.md"))
        );

        // Serving finds the legacy skill and rejects a mismatched lowercase query.
        let served_upper = serving(state, "Deploy", "Footnote").unwrap();
        assert_eq!(served_upper.0, legacy_live.join("SKILL.md"));
        assert_eq!(served_upper.1, "Footnote");
        assert_eq!(served_upper.2, 1);
        assert!(serving(state, "deploy", "footnote").is_none());

        // Incremental reindex_skill also finds and updates the legacy skill.
        fs::write(
            legacy_live.join("SKILL.md"),
            "---\nname: Deploy\ndescription: Updated legacy deploy description.\n---\nbody\n",
        )
        .unwrap();
        reindex_skill(state, "Deploy", "Footnote", true).unwrap();
        let map_after: Map<String, Value> = serde_json::from_slice(
            &fs::read(crate::skills::dir(state).join("agent.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            map_after[&expected_key]["description"],
            "Updated legacy deploy description."
        );

        // Once a new hashed layout exists, it takes precedence over the legacy folder.
        let cur_hist = history(state, "Footnote", &crate::skills::file_stem("Deploy"));
        let cur_live = agent_root
            .join(scope_dir("Footnote"))
            .join(crate::skills::file_stem("Deploy"));
        fs::create_dir_all(&cur_hist).unwrap();
        fs::create_dir_all(&cur_live).unwrap();
        write_json(
            &cur_hist.join("skill.json"),
            &json!({"name": "Deploy", "scope": "Footnote", "revision": 2, "dropped": false}),
        )
        .unwrap();
        fs::write(
            cur_live.join("SKILL.md"),
            "---\nname: Deploy\ndescription: Hashed deploy skill.\n---\nbody\n",
        )
        .unwrap();
        let served_cur = serving(state, "Deploy", "Footnote").unwrap();
        assert_eq!(served_cur.0, cur_live.join("SKILL.md"));
        assert_eq!(served_cur.2, 2);
    }

    #[test]
    fn serving_rejects_collided_legacy_skill_md_with_mismatched_name() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let agent_root = root(state);

        let legacy_hist = agent_root
            .join(".history")
            .join("project-Footnote")
            .join("Deploy");
        let legacy_live = agent_root.join("project-Footnote").join("Deploy");
        fs::create_dir_all(&legacy_hist).unwrap();
        fs::create_dir_all(&legacy_live).unwrap();
        write_json(
            &legacy_hist.join("skill.json"),
            &json!({"name": "Deploy", "scope": "Footnote", "revision": 1, "dropped": false}),
        )
        .unwrap();
        fs::write(
            legacy_live.join("SKILL.md"),
            "---\nname: deploy\ndescription: Collided lowercase skill.\n---\nwrong\n",
        )
        .unwrap();

        assert!(serving(state, "Deploy", "Footnote").is_none());

        fs::write(
            legacy_live.join("SKILL.md"),
            "---\nname: Deploy\ndescription: Matching uppercase skill.\n---\nright\n",
        )
        .unwrap();
        let served_ok = serving(state, "Deploy", "Footnote").unwrap();
        assert_eq!(served_ok.0, legacy_live.join("SKILL.md"));
        assert_eq!(served_ok.1, "Footnote");
        assert_eq!(served_ok.2, 1);
    }

    #[test]
    fn end_trials_rolls_back_legacy_uppercase_trial() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let agent_root = root(state);

        let legacy_hist = agent_root
            .join(".history")
            .join("project-Footnote")
            .join("Deploy");
        let legacy_live = agent_root.join("project-Footnote").join("Deploy");
        let rev1_files = legacy_hist.join("1").join("files");
        let rev2_files = legacy_hist.join("2").join("files");
        fs::create_dir_all(&rev1_files).unwrap();
        fs::create_dir_all(&rev2_files).unwrap();
        fs::create_dir_all(&legacy_live).unwrap();

        let v1 = "---\nname: Deploy\ndescription: Good legacy deploy skill.\n---\nrev 1\n";
        let v2 = "---\nname: Deploy\ndescription: Worse legacy deploy skill.\n---\nrev 2\n";
        fs::write(rev1_files.join("SKILL.md"), v1).unwrap();
        fs::write(rev2_files.join("SKILL.md"), v2).unwrap();
        fs::write(legacy_live.join("SKILL.md"), v2).unwrap();
        write_json(
            &legacy_hist.join("1").join("meta.json"),
            &json!({"revision": 1, "reason": "initial", "by": "user", "status": "live", "changed": ["SKILL.md"]}),
        )
        .unwrap();
        write_json(
            &legacy_hist.join("2").join("meta.json"),
            &json!({"revision": 2, "reason": "agent tweak", "by": "agent", "status": "live", "changed": ["SKILL.md"]}),
        )
        .unwrap();
        write_json(
            &legacy_hist.join("skill.json"),
            &json!({
                "name": "Deploy",
                "scope": "Footnote",
                "revision": 2,
                "dropped": false,
                "trial": {"revision": 2, "previous": 1}
            }),
        )
        .unwrap();

        let row = |event: &str, rev: u64, ok: Option<bool>| crate::skill_outcomes::OutcomeRow {
            project: "Footnote".into(),
            skill: "Deploy".into(),
            event: event.into(),
            ok,
            scope: Some("Footnote".into()),
            rev: Some(rev),
            ..Default::default()
        };
        let rows = vec![
            row("suggested", 1, None),
            row("read", 1, None),
            row("run", 1, Some(true)),
            row("suggested", 1, None),
            row("read", 1, None),
            row("run", 1, Some(true)),
            row("suggested", 2, None),
            row("read", 2, None),
            row("run", 2, Some(false)),
            row("suggested", 2, None),
            row("read", 2, None),
            row("run", 2, Some(false)),
        ];

        let decided = end_trials_with_rows(state, 2, &rows).unwrap();
        assert_eq!(decided.len(), 1);
        assert_eq!(decided[0]["name"], "Deploy");
        assert_eq!(decided[0]["scope"], "Footnote");
        assert_eq!(decided[0]["trial"]["verdict"], "rolled back");
        assert_eq!(decided[0]["trial"]["revision"]["failures"], 2);

        assert_eq!(
            fs::read_to_string(legacy_live.join("SKILL.md")).unwrap(),
            v1
        );
        let meta = read_json(&legacy_hist.join("skill.json")).unwrap();
        assert_eq!(meta["revision"], 3);
        assert_eq!(meta["dropped"], false);
        assert!(meta["trial"].is_null());
        assert_eq!(
            read_json(&legacy_hist.join("2").join("meta.json")).unwrap()["trial"]["verdict"],
            "rolled back"
        );
        assert_eq!(
            read_json(&legacy_hist.join("3").join("meta.json")).unwrap()["reason"],
            "rolled back revision 2 after its trial"
        );
        assert!(trials(state).is_empty());

        let served_after = serving(state, "Deploy", "Footnote").unwrap();
        assert_eq!(served_after.0, legacy_live.join("SKILL.md"));
        assert_eq!(served_after.1, "Footnote");
        assert_eq!(served_after.2, 3);
        assert!(serving(state, "deploy", "footnote").is_none());
    }

    #[test]
    fn end_trials_rolls_back_legacy_uppercase_trial_in_global_scope() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let agent_root = root(state);
        let legacy_hist = agent_root.join(".history").join("global").join("Deploy");
        let legacy_live = agent_root.join("global").join("Deploy");
        let rev1_files = legacy_hist.join("1").join("files");
        let rev2_files = legacy_hist.join("2").join("files");
        fs::create_dir_all(&rev1_files).unwrap();
        fs::create_dir_all(&rev2_files).unwrap();
        fs::create_dir_all(&legacy_live).unwrap();

        let v1 = "---\nname: Deploy\ndescription: Good global deploy skill.\n---\nrev 1\n";
        let v2 = "---\nname: Deploy\ndescription: Worse global deploy skill.\n---\nrev 2\n";
        fs::write(rev1_files.join("SKILL.md"), v1).unwrap();
        fs::write(rev2_files.join("SKILL.md"), v2).unwrap();
        fs::write(legacy_live.join("SKILL.md"), v2).unwrap();
        write_json(
            &legacy_hist.join("1").join("meta.json"),
            &json!({"revision": 1, "reason": "initial", "by": "user", "status": "live", "changed": ["SKILL.md"]}),
        )
        .unwrap();
        write_json(
            &legacy_hist.join("2").join("meta.json"),
            &json!({"revision": 2, "reason": "agent tweak", "by": "agent", "status": "live", "changed": ["SKILL.md"]}),
        )
        .unwrap();
        write_json(
            &legacy_hist.join("skill.json"),
            &json!({
                "name": "Deploy",
                "scope": "global",
                "revision": 2,
                "dropped": false,
                "trial": {"revision": 2, "previous": 1}
            }),
        )
        .unwrap();

        let row = |event: &str, rev: u64, ok: Option<bool>| crate::skill_outcomes::OutcomeRow {
            project: "global".into(),
            skill: "Deploy".into(),
            event: event.into(),
            ok,
            scope: Some("global".into()),
            rev: Some(rev),
            ..Default::default()
        };
        let rows = vec![
            row("suggested", 1, None),
            row("read", 1, None),
            row("run", 1, Some(true)),
            row("suggested", 1, None),
            row("read", 1, None),
            row("run", 1, Some(true)),
            row("suggested", 2, None),
            row("read", 2, None),
            row("run", 2, Some(false)),
            row("suggested", 2, None),
            row("read", 2, None),
            row("run", 2, Some(false)),
        ];

        let decided = end_trials_with_rows(state, 2, &rows).unwrap();
        assert_eq!(decided.len(), 1);
        assert_eq!(decided[0]["trial"]["verdict"], "rolled back");
        assert_eq!(
            fs::read_to_string(legacy_live.join("SKILL.md")).unwrap(),
            v1
        );
        let served_after = serving(state, "Deploy", "global").unwrap();
        assert_eq!(served_after.0, legacy_live.join("SKILL.md"));
        assert_eq!(served_after.2, 3);
        assert!(trials(state).is_empty());
    }

    #[test]
    fn end_trials_refuses_to_overwrite_collided_legacy_skill_md() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let agent_root = root(state);
        let legacy_hist = agent_root.join(".history").join("global").join("Deploy");
        let legacy_live = agent_root.join("global").join("Deploy");
        let rev1_files = legacy_hist.join("1").join("files");
        let rev2_files = legacy_hist.join("2").join("files");
        fs::create_dir_all(&rev1_files).unwrap();
        fs::create_dir_all(&rev2_files).unwrap();
        fs::create_dir_all(&legacy_live).unwrap();

        let v1 = "---\nname: Deploy\ndescription: Good global deploy skill.\n---\nrev 1\n";
        let collided = "---\nname: deploy\ndescription: Different lowercase skill.\n---\nkeep me\n";
        fs::write(rev1_files.join("SKILL.md"), v1).unwrap();
        fs::write(rev2_files.join("SKILL.md"), v1).unwrap();
        fs::write(legacy_live.join("SKILL.md"), collided).unwrap();
        write_json(
            &legacy_hist.join("1").join("meta.json"),
            &json!({"revision": 1, "reason": "initial", "by": "user", "status": "live", "changed": ["SKILL.md"]}),
        )
        .unwrap();
        write_json(
            &legacy_hist.join("2").join("meta.json"),
            &json!({"revision": 2, "reason": "agent tweak", "by": "agent", "status": "live", "changed": ["SKILL.md"]}),
        )
        .unwrap();
        write_json(
            &legacy_hist.join("skill.json"),
            &json!({
                "name": "Deploy",
                "scope": "global",
                "revision": 2,
                "dropped": false,
                "trial": {"revision": 2, "previous": 1}
            }),
        )
        .unwrap();

        let row = |event: &str, rev: u64, ok: Option<bool>| crate::skill_outcomes::OutcomeRow {
            project: "global".into(),
            skill: "Deploy".into(),
            event: event.into(),
            ok,
            scope: Some("global".into()),
            rev: Some(rev),
            ..Default::default()
        };
        let rows = vec![
            row("suggested", 1, None),
            row("read", 1, None),
            row("run", 1, Some(true)),
            row("suggested", 1, None),
            row("read", 1, None),
            row("run", 1, Some(true)),
            row("suggested", 2, None),
            row("read", 2, None),
            row("run", 2, Some(false)),
            row("suggested", 2, None),
            row("read", 2, None),
            row("run", 2, Some(false)),
        ];

        let decided = end_trials_with_rows(state, 2, &rows).unwrap();
        assert!(decided.is_empty());
        assert_eq!(
            fs::read_to_string(legacy_live.join("SKILL.md")).unwrap(),
            collided
        );
        assert!(read_json(&legacy_hist.join("2").join("meta.json")).unwrap()["trial"].is_null());
        assert!(read_json(&legacy_hist.join("skill.json")).unwrap()["trial"].is_object());
    }
}
