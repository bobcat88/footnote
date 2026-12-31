//! Near-duplicate clustering, merge pass, proposal persistence, and interactive review.
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::Path;

use super::db::live;
use super::retire::{Ask, rotate_candidates};
use super::{
    CAP_PERCENT, MAX_CANDIDATES, MAX_CLUSTERS, MERGE_MAX_CHARS, MERGE_PROMPT, MERGE_TEXT_CHARS,
    MIN_SHARED, Memory, SIMILAR_PERCENT,
};

/// The groups the model proposed and code accepted, with how they were found.
pub(super) struct MergeReview {
    pub(super) review: &'static str,
    pub(super) clusters: Vec<Vec<i64>>,
    pub(super) groups: Vec<Group>,
    pub(super) skipped: Vec<Value>,
    pub(super) usage: Value,
    pub(super) next_cursor: i64,
}

/// A merge the model proposed that passed every check in code.
pub(super) struct Group {
    pub(super) proposal: Proposal,
    pub(super) plan: footnote_memory::MergePlan,
}

#[derive(Clone)]
pub(super) struct Proposal {
    pub(super) ids: Vec<i64>,
    pub(super) text: String,
    pub(super) reason: String,
}

impl Group {
    pub(super) fn describe(&self, n: usize, by_id: &HashMap<i64, &Memory>) -> Value {
        let sources: Vec<Value> = self
            .proposal
            .ids
            .iter()
            .filter_map(|id| by_id.get(id))
            .map(|m| json!({"id": m.id, "date": m.date, "text": m.text}))
            .collect();
        json!({"group": n, "scope": self.plan.scope, "kind": self.plan.kind, "source_ids": self.proposal.ids,
            "replacement": self.proposal.text, "tags": self.plan.tags, "code": self.plan.anchors,
            "reason": self.proposal.reason, "sources": sources})
    }
}

/// Finds clusters of near-duplicates, asks the model to merge them, and keeps only the groups that pass the checks.
pub(super) fn merge_pass(
    c: &rusqlite::Connection,
    live: &[Memory],
    taken: &HashSet<i64>,
    after_id: i64,
    skip_model: Option<&'static str>,
    ask: Ask<'_>,
) -> Result<MergeReview> {
    let (clusters, next_cursor) = clusters_after(live, taken, after_id);
    let mut out = MergeReview {
        review: if let Some(why) = skip_model {
            why
        } else if clusters.is_empty() {
            "no_candidates"
        } else {
            "completed"
        },
        clusters: clusters.clone(),
        groups: vec![],
        skipped: vec![],
        usage: Value::Null,
        next_cursor: if skip_model.is_some() {
            after_id
        } else {
            next_cursor
        },
    };
    if out.review != "completed" {
        return Ok(out);
    }
    let by_id: HashMap<i64, &Memory> = live.iter().map(|m| (m.id, m)).collect();
    let prompt = clusters
        .iter()
        .enumerate()
        .fold(MERGE_PROMPT.to_string(), |mut p, (i, ids)| {
            let members: Vec<Value> = ids
                .iter()
                .map(|id| json!({"id": id, "date": by_id[id].date, "text": by_id[id].text}))
                .collect();
            p += &json!({"cluster": i + 1, "scope": by_id[&ids[0]].scope, "kind": by_id[&ids[0]].kind, "memories": members})
                .to_string();
            p.push('\n');
            p
        });
    let (reply, usage) = ask(&prompt)?;
    out.usage = usage;
    let sent: HashMap<i64, &Memory> = clusters
        .iter()
        .flatten()
        .map(|id| (*id, by_id[id]))
        .collect();
    let (proposals, rejected) = parse_merge_reply(&reply, &sent)?;
    if rejected > 0 {
        out.skipped.push(json!({"why": "the model's answer broke a rule (an id it was not sent, a repeated id, two scopes or kinds, fewer than two memories or an unusable text)", "groups": rejected}));
    }
    for p in proposals {
        match footnote_memory::plan_merge(c, &p.ids) {
            Ok(plan) => out.groups.push(Group { proposal: p, plan }),
            Err(e) => out
                .skipped
                .push(json!({"source_ids": p.ids, "why": e.to_string()})),
        }
    }
    Ok(out)
}

/// Near-duplicate candidates, as ids: live project memories of one scope and kind that share many words, in groups of 2 to
/// `MAX_MERGE_GROUP`, newest first. Global memories (personal ones are not loaded at all), memories already retired in this
/// run and memories too long to show whole are never candidates. A shortcut: the same fact in entirely different words is not found.
#[cfg(test)]
pub(super) fn clusters(live: &[Memory], taken: &HashSet<i64>) -> Vec<Vec<i64>> {
    clusters_after(live, taken, 0).0
}

pub(super) fn clusters_after(
    live: &[Memory],
    taken: &HashSet<i64>,
    after_id: i64,
) -> (Vec<Vec<i64>>, i64) {
    let mut pool: Vec<&Memory> = live
        .iter()
        .filter(|m| {
            super::is_project_scope(&m.scope)
                && !m.handoff
                && !taken.contains(&m.id)
                && m.text.chars().count() <= MERGE_TEXT_CHARS
        })
        .collect();
    let next_cursor = rotate_candidates(&mut pool, after_id, MAX_CANDIDATES);
    // Only memories of one scope and kind are compared, so each bucket is its own problem.
    let mut buckets: HashMap<(&str, &str), Vec<usize>> = HashMap::new();
    for (i, m) in pool.iter().enumerate() {
        buckets
            .entry((m.scope.as_str(), m.kind.as_str()))
            .or_default()
            .push(i);
    }
    let mut parent: Vec<usize> = (0..pool.len()).collect();
    fn find(p: &mut [usize], mut i: usize) -> usize {
        while p[i] != i {
            p[i] = p[p[i]];
            i = p[i];
        }
        i
    }
    let mut ids = HashMap::new();
    for bucket in buckets.values().filter(|b| b.len() >= 2) {
        let stems: Vec<Vec<u32>> = bucket
            .iter()
            .map(|&i| stems(&pool[i].text, &mut ids))
            .collect();
        for x in 0..bucket.len() {
            for y in x + 1..bucket.len() {
                let shared = shared_count(&stems[x], &stems[y]);
                let all = stems[x].len() + stems[y].len() - shared;
                if shared >= MIN_SHARED && shared * 100 >= all * SIMILAR_PERCENT {
                    let (a, b) = (find(&mut parent, bucket[x]), find(&mut parent, bucket[y]));
                    parent[a.max(b)] = a.min(b);
                }
            }
        }
    }
    let mut by_root: HashMap<usize, Vec<i64>> = HashMap::new();
    for (i, m) in pool.iter().enumerate() {
        let root = find(&mut parent, i);
        by_root.entry(root).or_default().push(m.id);
    }
    let mut out: Vec<Vec<i64>> = by_root
        .into_values()
        .filter(|g| g.len() >= 2)
        .map(|mut g| {
            if g.len() > footnote_memory::MAX_MERGE_GROUP {
                if footnote_memory::MAX_MERGE_GROUP > 0 {
                    g.select_nth_unstable_by(footnote_memory::MAX_MERGE_GROUP - 1, |a, b| b.cmp(a));
                }
                g.truncate(footnote_memory::MAX_MERGE_GROUP);
            }
            g.sort_unstable();
            g
        })
        .collect();
    out.sort_by_key(|g| std::cmp::Reverse(g[g.len() - 1]));
    out.truncate(MAX_CLUSTERS);
    (out, next_cursor)
}

/// Words of four letters or more, cut to six: `connection` and `connections` count as one. Each word is
/// an id from `ids`; the list is sorted and holds no id twice.
fn stems(t: &str, ids: &mut HashMap<String, u32>) -> Vec<u32> {
    let mut out: Vec<u32> = t
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 4)
        .map(|w| {
            let next = ids.len() as u32;
            *ids.entry(w.to_lowercase().chars().take(6).collect())
                .or_insert(next)
        })
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// How many ids two sorted lists share.
fn shared_count(a: &[u32], b: &[u32]) -> usize {
    let (mut i, mut j, mut n) = (0, 0, 0);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                n += 1;
                i += 1;
                j += 1;
            }
        }
    }
    n
}

pub(super) fn parse_reply_json(reply: &str) -> Result<Value> {
    let json = reply
        .find('{')
        .zip(reply.rfind('}'))
        .and_then(|(start, end)| reply.get(start..=end))
        .context("the model's answer holds no JSON object")?;
    serde_json::from_str(json).context("the model's answer is not valid JSON")
}

/// The groups the model asked for. A group is dropped, whole, when it holds fewer than two ids, a repeated id, an id that
/// was not sent, an id another group already took, memories of two scopes or two kinds, or no usable text. Returns the
/// groups kept and how many were dropped.
pub(super) fn parse_merge_reply(
    reply: &str,
    sent: &HashMap<i64, &Memory>,
) -> Result<(Vec<Proposal>, usize)> {
    let v = parse_reply_json(reply)?;
    let (mut taken, mut kept, mut rejected) = (HashSet::new(), Vec::new(), 0);
    for g in v["merge"].as_array().into_iter().flatten() {
        let raw = g["ids"].as_array().map(Vec::as_slice).unwrap_or_default();
        let ids: Vec<i64> = raw.iter().filter_map(Value::as_i64).collect();
        let text = g["text"].as_str().map(str::trim).unwrap_or_default();
        let first = ids.first().and_then(|id| sent.get(id));
        let distinct: HashSet<i64> = ids.iter().copied().collect();
        let ok = (2..=footnote_memory::MAX_MERGE_GROUP).contains(&ids.len())
            && raw.len() == ids.len()
            && distinct.len() == ids.len()
            && ids.iter().all(|id| {
                !taken.contains(id)
                    && sent.get(id).is_some_and(|m| {
                        first.is_some_and(|f| m.scope == f.scope && m.kind == f.kind)
                    })
            })
            && !text.is_empty()
            && text.chars().count() <= MERGE_MAX_CHARS
            && !text.chars().any(|c| c.is_control() && c != '\n');
        if !ok {
            rejected += 1;
            continue;
        }
        taken.extend(ids.iter().copied());
        kept.push(Proposal {
            ids,
            text: text.to_string(),
            reason: g["reason"]
                .as_str()
                .unwrap_or("near-duplicates")
                .chars()
                .take(200)
                .collect(),
        });
    }
    Ok((kept, rejected))
}

fn merged_source_count(done: &[Value]) -> usize {
    done.iter()
        .filter_map(|d| d["source_ids"].as_array().map(Vec::len))
        .sum()
}

/// Merges the groups, one transaction each; a group that no longer applies is reported, not fatal.
/// Returns completed merges, failed groups, and any post-merge error so callers still account for
/// SQLite merges that already committed.
pub(super) fn apply_merges(
    db: &Path,
    settings: &Value,
    groups: &[Group],
) -> Result<(Vec<Value>, Vec<Value>, Option<anyhow::Error>)> {
    let (mut done, mut failed) = (vec![], vec![]);
    if groups.is_empty() {
        return Ok((done, failed, None));
    }
    let mut w = crate::app::open(db, true)?;
    for g in groups {
        match crate::memory::merge(&mut w, &g.proposal.ids, &g.proposal.text) {
            Ok(r) => done.push(json!({"merged": r["merged"], "source_ids": g.proposal.ids, "scope": g.plan.scope,
                "kind": g.plan.kind, "tags": g.plan.tags, "code": g.plan.anchors, "reason": g.proposal.reason})),
            Err(e) => failed.push(json!({"source_ids": g.proposal.ids, "why": e.to_string()})),
        }
    }
    // New memories are found by meaning once embedded; without models, keyword recall already has them.
    let models: Vec<std::path::PathBuf> = settings["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m.as_str().map(std::path::PathBuf::from))
        .filter(|p| p.join("manifest.json").is_file())
        .collect();
    let rebuild_err = if !done.is_empty() && !models.is_empty() {
        crate::semantic::rebuild(&mut w, &models).err()
    } else {
        None
    };
    Ok((done, failed, rebuild_err))
}

pub(super) fn proposal_file(state: &Path) -> std::path::PathBuf {
    state.join("memory-clean-merge.json")
}

fn canonical_db(path: &Path) -> std::path::PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// True when a saved proposal exists and at least one group fits its remaining allowance.
/// Legacy files without `remaining_cap` remain pending when they hold at least one group.
pub(super) fn has_pending_proposal(state: &Path) -> bool {
    let Ok(bytes) = footnote_core::bounded_read(&proposal_file(state)) else {
        return false;
    };
    let Ok(saved) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    let Some(groups) = saved["groups"].as_array().filter(|g| !g.is_empty()) else {
        return false;
    };
    match saved["remaining_cap"].as_u64() {
        Some(remaining) => groups.iter().any(|g| {
            g["ids"]
                .as_array()
                .is_some_and(|ids| !ids.is_empty() && ids.len() as u64 <= remaining)
        }),
        None => true,
    }
}

/// Pending groups, the canonical database path, and the remaining allowance from the run that proposed them.
pub(super) fn save_proposal(
    state: &Path,
    db: &Path,
    groups: &[Group],
    remaining_cap: usize,
) -> Result<()> {
    let path = proposal_file(state);
    if groups.is_empty() {
        let _ = std::fs::remove_file(path);
        return Ok(());
    }
    let list: Vec<Value> = groups
        .iter()
        .map(|g| {
            // The model's text may quote a credential from an old memory; never leave it on disk.
            let redact = |s| footnote_core::redact::redact_secrets(s).0;
            json!({"ids": g.proposal.ids, "text": redact(&g.proposal.text), "reason": redact(&g.proposal.reason)})
        })
        .collect();
    crate::atomic::write_bytes_atomic(
        &path,
        &serde_json::to_vec_pretty(&json!({
            "db": canonical_db(db),
            "groups": list,
            "remaining_cap": remaining_cap,
        }))?,
    )
}

/// Reserves the allowance and drops `fit_groups` from the proposal on disk before applying merges,
/// so a crash or post-commit write failure can never let deferred groups exceed the 15% cap.
/// If `apply` fails before opening/mutating the DB, restores `original_bytes`.
fn commit_merges(
    path: &Path,
    original_bytes: &[u8],
    cap: usize,
    fit_groups: &[Group],
    deferred_groups: &[Group],
    apply: impl FnOnce(&[Group]) -> Result<(Vec<Value>, Vec<Value>, Option<anyhow::Error>)>,
    save: impl Fn(&[Group], usize) -> Result<()>,
) -> Result<(Vec<Value>, Vec<Value>)> {
    let used: usize = fit_groups.iter().map(|g| g.proposal.ids.len()).sum();
    if !deferred_groups.is_empty() {
        save(deferred_groups, cap.saturating_sub(used))?;
    } else {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e).with_context(|| format!("failed to remove {}", path.display()));
            }
        }
    }
    let (done, failed, rebuild_err) = match apply(fit_groups) {
        Ok(out) => out,
        Err(err) => {
            // `apply_merges` only returns Err before opening/mutating the DB (0 committed merges).
            if let Err(restore_err) = crate::atomic::write_bytes_atomic(path, original_bytes) {
                return Err(err).context(format!(
                    "failed to restore merge proposal {}: {restore_err}",
                    path.display()
                ));
            }
            return Err(err);
        }
    };
    let actual_used = merged_source_count(&done);
    let remaining_cap = cap.saturating_sub(actual_used);
    if !deferred_groups.is_empty() && actual_used < used {
        save(deferred_groups, remaining_cap)?;
    }
    if let Some(err) = rebuild_err {
        return Err(err);
    }
    Ok((done, failed))
}

/// `--merge --approve all|1,3`: apply groups saved by the last `--merge --dry-run`. Every group is checked again against the
/// database as it is now, and the 15% cap applies. No picks displays the proposal for review.
pub(super) fn review_merges(
    state: &Path,
    db: &Path,
    settings: &Value,
    picks: &[String],
) -> Result<Value> {
    anyhow::ensure!(
        !crate::session_context::encrypted_store(db),
        "no merge for an encrypted store: a proposal would hold its memories as plaintext"
    );
    let path = proposal_file(state);
    let bytes = match footnote_core::bounded_read(&path) {
        Ok(b) => b,
        Err(e)
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) =>
        {
            anyhow::bail!(
                "no saved merge proposal: run `footnote memory-clean --merge --dry-run` first"
            );
        }
        Err(e) => return Err(e),
    };
    let saved: Value = serde_json::from_slice(&bytes)
        .context("no saved merge proposal: run `footnote memory-clean --merge --dry-run` first")?;
    let expected_db = match saved.get("db").and_then(Value::as_str) {
        Some(p) => canonical_db(Path::new(p)),
        None => canonical_db(&crate::status::memory_db(state)?),
    };
    let actual_db = canonical_db(db);
    anyhow::ensure!(
        actual_db == expected_db,
        "saved merge proposal is for {}, not {}",
        expected_db.display(),
        actual_db.display()
    );
    let all: Vec<Proposal> = saved["groups"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|g| {
            Some(Proposal {
                ids: g["ids"]
                    .as_array()?
                    .iter()
                    .filter_map(Value::as_i64)
                    .collect(),
                text: g["text"].as_str()?.to_string(),
                reason: g["reason"].as_str().unwrap_or_default().to_string(),
            })
        })
        .collect();
    let chosen: Vec<usize> = if picks.is_empty() || picks.iter().any(|p| p == "all") {
        (1..=all.len()).collect()
    } else {
        let mut n = Vec::new();
        for p in picks {
            let i: usize = p
                .trim()
                .parse()
                .with_context(|| format!("`{p}` is not a group number or `all`"))?;
            anyhow::ensure!(
                (1..=all.len()).contains(&i),
                "there is no group {i}: the proposal has {}",
                all.len()
            );
            if !n.contains(&i) {
                n.push(i);
            }
        }
        n
    };
    let c = crate::app::open(db, false)?;
    let live = live(&c)?;
    let by_id: HashMap<i64, &Memory> = live.iter().map(|m| (m.id, m)).collect();
    let (mut groups, mut skipped, mut taken) = (Vec::new(), Vec::new(), HashSet::new());
    for i in chosen {
        let p = all[i - 1].clone();
        // The proposal file is not trusted: the checks run again on the database as it is now, and a memory goes in one group.
        let live_ids = p.ids.iter().all(|id| by_id.contains_key(id));
        let text_ok = !p.text.trim().is_empty()
            && p.text.chars().count() <= MERGE_MAX_CHARS
            && !p.text.chars().any(|c| c.is_control() && c != '\n');
        match footnote_memory::plan_merge(&c, &p.ids) {
            Ok(plan) if live_ids && text_ok && p.ids.iter().all(|id| !taken.contains(id)) => {
                taken.extend(p.ids.iter().copied());
                groups.push(Group { proposal: p, plan });
            }
            Ok(_) => skipped.push(
                json!({"group": i, "source_ids": p.ids, "why": "a source is no longer live or is in another chosen group, or the text is unusable"}),
            ),
            Err(e) => skipped.push(json!({"group": i, "source_ids": p.ids, "why": e.to_string()})),
        }
    }
    let cap = live.len() * CAP_PERCENT / 100;
    let cap = saved["remaining_cap"]
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .map_or(cap, |remaining| cap.min(remaining));
    let sources: usize = groups.iter().map(|g| g.proposal.ids.len()).sum();
    let over_cap = sources > cap;
    let mut report =
        json!({"live": live.len(), "cap": cap, "over_cap": over_cap, "skipped": skipped});
    let describe_groups = |slice: &[Group]| {
        slice
            .iter()
            .map(|g| {
                let number = all
                    .iter()
                    .position(|p| p.ids == g.proposal.ids)
                    .map_or(0, |idx| idx + 1);
                g.describe(number, &by_id)
            })
            .collect::<Vec<_>>()
    };
    if picks.is_empty() {
        report["proposed"] = json!(describe_groups(&groups));
        return Ok(report);
    }
    if groups.is_empty() {
        report["merged"] = json!([]);
        report["failed"] = json!([]);
        let _ = std::fs::remove_file(&path);
        return Ok(report);
    }
    let mut used = 0;
    let (mut fit_groups, mut deferred_groups) = (Vec::new(), Vec::new());
    for g in groups {
        let count = g.proposal.ids.len();
        if used + count <= cap {
            used += count;
            fit_groups.push(g);
        } else {
            deferred_groups.push(g);
        }
    }
    if fit_groups.is_empty() {
        report["would_merge"] = json!(describe_groups(&deferred_groups));
        report["note"] = json!(
            "no proposed group fits the remaining merge cap; run `footnote memory-clean --merge --dry-run` to propose again with a fresh allowance"
        );
        return Ok(report);
    }
    let (done, failed) = commit_merges(
        &path,
        &bytes,
        cap,
        &fit_groups,
        &deferred_groups,
        |groups| apply_merges(db, settings, groups),
        |groups, remaining_cap| save_proposal(state, db, groups, remaining_cap),
    )?;
    report["merged"] = json!(done);
    report["failed"] = json!(failed);
    if !deferred_groups.is_empty() {
        report["would_merge"] = json!(describe_groups(&deferred_groups));
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_merges_refuses_linked_and_oversized_proposal_files() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real-state");
        std::fs::create_dir_all(&real).unwrap();
        let db = real.join("memory.db");

        // Missing proposal keeps the user-facing NotFound message.
        let missing = review_merges(&real, &db, &json!({}), &[])
            .unwrap_err()
            .to_string();
        assert!(missing.contains("no saved merge proposal"), "{missing}");

        // Oversized proposal file is refused rather than read into memory.
        let prop = proposal_file(&real);
        let f = std::fs::File::create(&prop).unwrap();
        f.set_len(footnote_core::MAX_FILE + 1).unwrap();
        drop(f);
        let big = review_merges(&real, &db, &json!({}), &[])
            .unwrap_err()
            .to_string();
        assert!(big.contains("exceeds 16 MiB"), "{big}");

        // Linked state dir and linked proposal path are both refused without reading through links.
        std::fs::write(&prop, r#"{"groups":[]}"#).unwrap();
        let linked = dir.path().join("linked-state");
        let make_link = |target: &Path, link: &Path| {
            #[cfg(windows)]
            {
                let status = std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(link)
                    .arg(target)
                    .status()
                    .unwrap();
                assert!(status.success(), "mklink /J failed");
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(target, link).unwrap();
            }
        };
        make_link(&real, &linked);
        let link_err = format!(
            "{:#}",
            review_merges(&linked, &db, &json!({}), &[]).unwrap_err()
        );
        assert!(link_err.contains("symlinks/reparse"), "{link_err}");

        // Replacing the proposal file itself with a link reaches bounded_read(&path) directly.
        std::fs::remove_file(&prop).unwrap();
        let target_dir = dir.path().join("target-dir");
        std::fs::create_dir_all(&target_dir).unwrap();
        make_link(&target_dir, &prop);
        let prop_link_err = format!(
            "{:#}",
            review_merges(&real, &db, &json!({}), &[]).unwrap_err()
        );
        assert!(
            prop_link_err.contains("symlinks/reparse"),
            "{prop_link_err}"
        );
    }

    #[test]
    fn clusters_exclude_legacy_user_scope() {
        let mk = |id, scope: &str, text: &str| Memory {
            id,
            kind: "fact".into(),
            scope: scope.into(),
            date: "2026-12-01".into(),
            text: text.into(),
            handoff: false,
            context: None,
            saved_at: None,
        };
        let live = [
            mk(1, "user", "Connection pool size is 64 connections."),
            mk(2, "user", "The connection pool size: 64 connections."),
            mk(3, " User ", "Connection pool size is 64 connections."),
            mk(4, " User ", "The connection pool size: 64 connections."),
            mk(5, "alpha", "Connection pool size is 64 connections."),
            mk(6, "alpha", "The connection pool size: 64 connections."),
        ];
        assert_eq!(clusters(&live, &HashSet::new()), vec![vec![5, 6]]);
    }

    #[test]
    fn review_merges_does_not_spend_cap_for_failed_group() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("memory.db");
        let mut items = vec![
            json!({"kind": "fact", "scope": "alpha", "text": "Pool size is 64 connections.", "observed_at": "2026-12-01"}),
            json!({"kind": "fact", "scope": "alpha", "text": "Pool size equals 64 connections.", "observed_at": "2026-12-01"}),
            json!({"kind": "fact", "scope": "alpha", "text": "Retry budget is 5 attempts.", "observed_at": "2026-12-01"}),
            json!({"kind": "fact", "scope": "alpha", "text": "Retry budget equals 5 attempts.", "observed_at": "2026-12-01"}),
            json!({"kind": "fact", "scope": "alpha", "text": "Existing twin text for failure test.", "observed_at": "2026-12-01"}),
        ];
        for i in 0..15 {
            items.push(json!({
                "kind": "fact",
                "scope": "alpha",
                "text": format!("Unrelated filler note {i} with distinct token tok{i}."),
                "observed_at": "2026-12-01"
            }));
        }
        let mut c = crate::app::open(&db, true).unwrap();
        let saved = crate::memory::remember(&mut c, &json!(items), &[], "cli").unwrap();
        let ids: Vec<i64> = saved["stored"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["id"].as_i64().unwrap())
            .collect();
        drop(c);

        let prop = proposal_file(dir.path());
        std::fs::write(
            &prop,
            serde_json::to_vec_pretty(&json!({
                "db": canonical_db(&db),
                "remaining_cap": 3,
                "groups": [
                    {"ids": [ids[0], ids[1]], "text": "Existing twin text for failure test.", "reason": "will fail"},
                    {"ids": [ids[2], ids[3]], "text": "Unique merged text for group two.", "reason": "deferred"}
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        let first = review_merges(dir.path(), &db, &json!({}), &["all".into()]).unwrap();
        assert_eq!(first["merged"], json!([]));
        assert_eq!(first["failed"].as_array().unwrap().len(), 1);
        let saved_after: Value = serde_json::from_slice(&std::fs::read(&prop).unwrap()).unwrap();
        assert_eq!(saved_after["remaining_cap"], 3);
        assert_eq!(saved_after["groups"].as_array().unwrap().len(), 1);
        assert_eq!(saved_after["groups"][0]["ids"], json!([ids[2], ids[3]]));

        let second = review_merges(dir.path(), &db, &json!({}), &["all".into()]).unwrap();
        assert_eq!(second["merged"].as_array().unwrap().len(), 1);
        assert!(!prop.exists());
    }

    #[test]
    fn commit_merges_reserves_before_apply_and_keeps_reserved_cap_on_refund_failure() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("memory.db");
        let path = proposal_file(dir.path());
        let mut c = crate::app::open(&db, true).unwrap();
        let saved = crate::memory::remember(
            &mut c,
            &json!([
                {"kind": "fact", "scope": "alpha", "text": "Pool size is 64.", "observed_at": "2026-12-01"},
                {"kind": "fact", "scope": "alpha", "text": "Pool size equals 64.", "observed_at": "2026-12-01"},
                {"kind": "fact", "scope": "alpha", "text": "Retry budget is 5.", "observed_at": "2026-12-01"},
                {"kind": "fact", "scope": "alpha", "text": "Retry budget equals 5.", "observed_at": "2026-12-01"}
            ]),
            &[],
            "cli",
        )
        .unwrap();
        let ids: Vec<i64> = saved["stored"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["id"].as_i64().unwrap())
            .collect();
        let mk_group = |pair: [i64; 2], text: &str| Group {
            proposal: Proposal {
                ids: pair.to_vec(),
                text: text.into(),
                reason: "r".into(),
            },
            plan: footnote_memory::plan_merge(&c, &pair).unwrap(),
        };
        let fit = [mk_group([ids[0], ids[1]], "merged one")];
        let deferred = [mk_group([ids[2], ids[3]], "merged two")];
        drop(c);
        let original = serde_json::to_vec_pretty(&json!({
            "db": canonical_db(&db),
            "remaining_cap": 3,
            "groups": [
                {"ids": [ids[0], ids[1]], "text": "merged one", "reason": "r"},
                {"ids": [ids[2], ids[3]], "text": "merged two", "reason": "r"}
            ]
        }))
        .unwrap();
        std::fs::write(&path, &original).unwrap();

        // 1. Pre-commit apply failure restores the original proposal bytes on disk.
        let err = commit_merges(
            &path,
            &original,
            3,
            &fit,
            &deferred,
            |_| {
                let reserved: Value =
                    serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                assert_eq!(reserved["remaining_cap"], 1);
                assert_eq!(reserved["groups"].as_array().unwrap().len(), 1);
                assert_eq!(reserved["groups"][0]["ids"], json!([ids[2], ids[3]]));
                anyhow::bail!("open failed before commit")
            },
            |groups, rem| save_proposal(dir.path(), &db, groups, rem),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("open failed before commit"));
        assert_eq!(std::fs::read(&path).unwrap(), original);

        // 2. Post-commit refund failure does NOT restore the old allowance on disk.
        let calls = std::cell::Cell::new(0usize);
        let err = commit_merges(
            &path,
            &original,
            3,
            &fit,
            &deferred,
            |_| {
                let reserved: Value =
                    serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                assert_eq!(reserved["remaining_cap"], 1);
                Ok((
                    vec![],
                    vec![json!({"source_ids": [ids[0], ids[1]], "why": "failed"})],
                    None,
                ))
            },
            |groups, rem| {
                let n = calls.get();
                calls.set(n + 1);
                if n == 0 {
                    save_proposal(dir.path(), &db, groups, rem)
                } else {
                    anyhow::bail!("disk full on refund")
                }
            },
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("disk full on refund"));
        assert_eq!(calls.get(), 2);
        let on_disk: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(on_disk["remaining_cap"], 1);
        assert_eq!(on_disk["groups"].as_array().unwrap().len(), 1);
        assert_eq!(on_disk["groups"][0]["ids"], json!([ids[2], ids[3]]));

        // 3. Successful refund raises remaining_cap back to unused allowance.
        let (done, failed) = commit_merges(
            &path,
            &original,
            3,
            &fit,
            &deferred,
            |_| {
                Ok((
                    vec![],
                    vec![json!({"source_ids": [ids[0], ids[1]], "why": "failed"})],
                    None,
                ))
            },
            |groups, rem| save_proposal(dir.path(), &db, groups, rem),
        )
        .unwrap();
        assert!(done.is_empty());
        assert_eq!(failed.len(), 1);
        let refunded: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(refunded["remaining_cap"], 3);
        assert_eq!(refunded["groups"][0]["ids"], json!([ids[2], ids[3]]));
    }
}
