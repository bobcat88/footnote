//! Skill trial tracking, outcome tallies, listing, serving, and theme reindexing.
use anyhow::{Context, Result, ensure};
use serde_json::{Map, Value, json};
use std::fs;
use std::path::{Path, PathBuf};

use super::review::{meta_path, restore_locked};
use super::{
    SKILL_LOCK, THEME, history, live, lock_skill, read_json, root, scope_dir, sha256, write_json,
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
        let copy = read_json(
            &history(state, scope, &stem)
                .join(prev.to_string())
                .join("meta.json"),
        )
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
        let still_on_trial = read_json(&meta_path(state, scope, &stem))
            .is_some_and(|cur| cur["trial"]["revision"] == n && cur["trial"]["previous"] == prev);
        if !still_on_trial {
            continue;
        }
        let rev_meta = history(state, scope, &stem)
            .join(n.to_string())
            .join("meta.json");
        if let Some(mut r) = read_json(&rev_meta) {
            r["trial"] = result.clone();
            write_json(&rev_meta, &r)?;
        }
        if worse {
            restore_locked(
                state,
                name,
                scope,
                &stem,
                prev,
                &format!("rolled back revision {n} after its trial"),
            )?;
        } else {
            let meta_file = meta_path(state, scope, &stem);
            if let Some(mut meta) = read_json(&meta_file) {
                meta["trial"] = Value::Null;
                write_json(&meta_file, &meta)?;
            }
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
    let stem = crate::skills::file_stem(name);
    [project, "global"].into_iter().find_map(|scope| {
        let meta_file = meta_path(state, scope, &stem);
        let md = live(state, scope, &stem).join("SKILL.md");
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
    let lock_path = history(state, scope, stem).join(SKILL_LOCK);
    let _lock = footnote_core::no_links(&lock_path)
        .ok()
        .and_then(|()| fs::OpenOptions::new().read(true).open(&lock_path).ok())
        .and_then(|f| f.lock_shared().ok().map(|_| f));
    footnote_core::no_links(md)?;
    let meta = read_json(meta_file).context("unreadable skill.json")?;
    let (Some(rev), Some(name)) = (meta["revision"].as_u64(), meta["name"].as_str()) else {
        return Ok(None);
    };
    let is_live = meta["dropped"] == false && fs::symlink_metadata(md).is_ok_and(|m| m.is_file());
    Ok(is_live.then(|| (name.to_string(), rev)))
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
    footnote_core::no_links(&lock_path)?;
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    lock.lock()?;
    footnote_core::no_links(&lock_path)?;
    let built = (|| -> Result<()> {
        let stem = crate::skills::file_stem(name);
        let key = doc_key(scope, &stem);
        let docs = dir.join(".docs");
        let done = if is_live {
            let md = live(state, scope, &stem).join("SKILL.md");
            match fs::read_to_string(&md)
                .ok()
                .as_deref()
                .and_then(crate::skills::front_matter)
            {
                Some((_, desc)) => {
                    let entry =
                        json!({"name": name, "path": md, "description": desc, "scope": scope});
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
    })();
    lock.unlock()?;
    built
}

pub(super) fn reindex_locked(state: &Path) -> Result<()> {
    crate::skills::clear_index(state, THEME)?;
    let mut found = Map::new();
    for m in all(state).into_iter().filter(|m| m["dropped"] == false) {
        let (Some(name), Some(scope)) = (m["name"].as_str(), m["scope"].as_str()) else {
            continue;
        };
        let stem = crate::skills::file_stem(name);
        let md = live(state, scope, &stem).join("SKILL.md");
        let Some((_, desc)) = fs::read_to_string(&md)
            .ok()
            .as_deref()
            .and_then(crate::skills::front_matter)
        else {
            continue;
        };
        found.insert(
            doc_key(scope, &stem),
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
