//! Candidate rotation, deterministic retirement, and model-assisted retire pass.
use anyhow::{Context, Result, bail};
use footnote_search::store::{MEMORY_SCOPE, PUBLIC_MEMORY};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::Path;

use super::agent::{ask_claude, ask_codex, pick};
use super::anchors::sweep_with_conn;
use super::db::{deterministic, live, parse_reply};
use super::merge::{MergeReview, merge_pass, proposal_file, save_proposal};
use super::schedule::{file, lock_clean_state, read_state, scrub_sealed_state, write_state};
use super::{CAP_PERCENT, MAX_CANDIDATES, Memory, PROMPT, Passes, TEXT_CHARS};
use crate::session_context::encrypted_store;

pub(super) type Ask<'a> = &'a dyn Fn(&str) -> Result<(String, Value)>;

/// Rotate `items` by ascending `id` starting strictly after `after_id` (wrapping around), then bound to `max` (#223).
/// Returns the last selected `id` as the next cursor (or `after_id` when empty).
pub(super) fn rotate_candidates(items: &mut Vec<&Memory>, after_id: i64, max: usize) -> i64 {
    items.sort_by_key(|m| m.id);
    if items.is_empty() || max == 0 {
        items.clear();
        return after_id;
    }
    let split = items.partition_point(|m| m.id <= after_id);
    items.rotate_left(split);
    items.truncate(max);
    items.last().map_or(after_id, |m| m.id)
}

pub(crate) use footnote_core::resolve_on_path as resolve_agent_on_path;

/// One cleaning run: where it reads and writes, what it may change, and the stale-anchor sweep's scope.
pub(super) struct Run<'a> {
    db: &'a Path,
    state: &'a Path,
    dry_run: bool,
    passes: Passes,
    root: Option<&'a Path>,
    project: Option<&'a str>,
    code_db: Option<&'a Path>,
    skip_model: Option<&'static str>,
}

/// One memory a run retires or would retire, the reason, and who picked it (`"rule"` or `"model"`).
pub(super) struct Retirement {
    id: i64,
    why: String,
    by: &'static str,
}

/// The retire passes' picks in apply order (rule picks first, then model picks, each by ascending id).
pub(super) struct RetireReview {
    picks: Vec<Retirement>,
    review: &'static str,
    usage: Value,
    next_cursor: i64,
}

/// The cursors the next run starts from.
#[derive(Clone, Copy)]
pub(super) struct Cursors {
    review: i64,
    merge: i64,
}

/// Actual retirements and the picks left outside the budget (all picks on a dry run).
pub(super) struct Applied<'a> {
    cap: usize,
    over_cap: bool,
    retired: Vec<&'a Retirement>,
    deferred: &'a [Retirement],
}

fn select_clean_model<'a>(
    agent: Option<&str>,
    model: Option<&'a str>,
    settings: &'a Value,
) -> Option<&'a str> {
    let saved_model = settings["clean_model"].as_str().filter(|m| !m.is_empty());
    model.or_else(|| {
        if agent.is_some() && agent != settings["clean_agent"].as_str() {
            None
        } else {
            saved_model
        }
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn clean(
    db: &Path,
    state: &Path,
    settings: &Value,
    dry_run: bool,
    agent: Option<&str>,
    model: Option<&str>,
    passes: Passes,
    root: Option<&Path>,
    project: Option<&str>,
    code_db: Option<&Path>,
) -> Result<Value> {
    if !db.exists() {
        return Ok(json!({"retired": [], "note": "no memories yet"}));
    }
    // An encrypted store never reaches an agent, so it needs none registered (#1143).
    let (agent, model) = if encrypted_store(db) {
        (
            agent.unwrap_or("none").to_string(),
            model.unwrap_or_default().to_string(),
        )
    } else {
        pick(
            agent.or(settings["clean_agent"].as_str()),
            select_clean_model(agent, model, settings),
        )?
    };
    let program = resolve_agent_on_path(
        &agent,
        &std::env::var_os("PATH").unwrap_or_default(),
        std::env::var_os("PATHEXT").as_deref(),
        &[&std::env::current_dir().context("cannot get the memory-clean working directory")?],
    );
    let skip_model = (agent == "codex" && program.is_none()).then_some("skipped_agent_not_found");
    let ask = |prompt: &str| {
        let program = program.as_deref().with_context(|| {
            format!(
                "no eligible `{agent}` executable on PATH outside the current working directory"
            )
        })?;
        match agent.as_str() {
            "claude" => ask_claude(program, state, &model, prompt),
            "codex" => ask_codex(program, state, &model, prompt),
            other => bail!("unknown agent `{other}`: use claude or codex"),
        }
    };
    let run = Run {
        db,
        state,
        dry_run,
        passes,
        root,
        project,
        code_db,
        skip_model,
    };
    let mut report = clean_with_inner(&run, &ask)?;
    report["agent"] = json!(agent);
    report["model"] = json!(model);
    Ok(report)
}

#[allow(clippy::too_many_arguments)]
#[cfg(test)]
pub(super) fn clean_with(
    db: &Path,
    state: &Path,
    dry_run: bool,
    _agent: &str,
    passes: Passes,
    root: Option<&Path>,
    project: Option<&str>,
    code_db: Option<&Path>,
    ask: Ask<'_>,
) -> Result<Value> {
    let run = Run {
        db,
        state,
        dry_run,
        passes,
        root,
        project,
        code_db,
        skip_model: None,
    };
    clean_with_inner(&run, ask)
}

pub(super) fn clean_with_inner(run: &Run<'_>, ask: Ask<'_>) -> Result<Value> {
    // The run's state and proposal are written last, and their writer refuses a link on the path: refuse it now, before
    // the agent is paid and memories are retired.
    footnote_core::no_links(&file(run.state))?;
    footnote_core::no_links(&proposal_file(run.state))?;
    let read = crate::app::open(run.db, false)?;
    let sealed = encrypted_store(run.db) || footnote_search::store::is_encrypted_conn(&read);
    // Fail closed: nothing of an encrypted store goes to an agent CLI, or to a state file as text (#1134).
    let run = &Run {
        skip_model: sealed
            .then_some("skipped_encrypted_store")
            .or(run.skip_model),
        ..*run
    };
    let live = live(&read)?;
    let mut stale_anchors =
        sweep_with_conn(&read, run.state, run.root, run.project, run.code_db, false)?;
    if sealed {
        stale_anchors["stale"] = json!([]);
        scrub_sealed_state(run.state)?;
    }
    let prev_state = read_state(run.state);
    let review_cursor = prev_state["review_cursor"].as_i64().unwrap_or(0);
    let merge_cursor = prev_state["merge_cursor"].as_i64().unwrap_or(0);
    let review = retire_pass(run, &live, review_cursor, ask)?;
    let full_cap = (live.len() * CAP_PERCENT / 100).max(1);
    let merge_skip = (full_cap < 2)
        .then_some("skipped_cap_too_small")
        .or(run.skip_model);
    let mut merging = if run.passes.merge {
        let taken: HashSet<i64> = review.picks.iter().map(|r| r.id).collect();
        Some(merge_pass(
            &read,
            &live,
            &taken,
            merge_cursor,
            merge_skip,
            ask,
        )?)
    } else {
        None
    };
    let next = Cursors {
        review: review.next_cursor,
        merge: merging.as_ref().map_or(merge_cursor, |m| m.next_cursor),
    };
    let merge_sources: usize = merging
        .iter()
        .flat_map(|m| &m.groups)
        .map(|g| g.proposal.ids.len())
        .sum();
    let merge_completed = merging.as_ref().is_some_and(|m| m.review == "completed");
    let applied = apply_retirements(
        run,
        live.len(),
        &review.picks,
        merge_sources,
        next,
        merge_completed,
    )?;
    if let Some(m) = &mut merging {
        m.groups.retain(|g| g.proposal.ids.len() <= applied.cap);
        if !sealed {
            let remaining_cap = applied.cap.saturating_sub(applied.retired.len());
            let has_fit = m
                .groups
                .iter()
                .any(|g| g.proposal.ids.len() <= remaining_cap);
            if !run.dry_run && !has_fit {
                m.groups.clear();
            }
            save_proposal(run.state, run.db, &m.groups, remaining_cap)?;
        }
    }
    Ok(build_report(
        run,
        &live,
        &review,
        merging.as_ref(),
        &applied,
        next,
        &stale_anchors,
    ))
}

pub(super) fn retire_pass(
    run: &Run<'_>,
    live: &[Memory],
    after_id: i64,
    ask: Ask<'_>,
) -> Result<RetireReview> {
    if !run.passes.retire {
        return Ok(RetireReview {
            picks: vec![],
            review: "not_run",
            usage: Value::Null,
            next_cursor: after_id,
        });
    }
    let mut picks: Vec<Retirement> = deterministic(
        live,
        &footnote_core::config::memory_ttl(run.state),
        footnote_memory::now_secs(),
    )
    .into_iter()
    .map(|(id, why, by)| Retirement { id, why, by })
    .collect();
    let taken: HashSet<i64> = picks.iter().map(|r| r.id).collect();
    let mut candidates: Vec<&Memory> = live
        .iter()
        // The rules above handle handoffs: the model cannot see which thread each one belongs to.
        .filter(|m| super::is_project_scope(&m.scope) && !m.handoff && !taken.contains(&m.id))
        .collect();
    let next_cursor = if run.skip_model.is_none() {
        rotate_candidates(&mut candidates, after_id, MAX_CANDIDATES)
    } else {
        after_id
    };
    let mut usage = Value::Null;
    let review = if let Some(why) = run.skip_model {
        why
    } else if candidates.is_empty() {
        "no_candidates"
    } else {
        "completed"
    };
    if review == "completed" {
        let prompt = candidates.iter().fold(PROMPT.to_string(), |mut p, m| {
            let text: String = m.text.chars().take(TEXT_CHARS).collect();
            p += &json!({"id": m.id, "kind": m.kind, "scope": m.scope, "date": m.date, "text": text}).to_string();
            p.push('\n');
            p
        });
        let (reply, u) = ask(&prompt)?;
        usage = u;
        let allowed: HashSet<i64> = candidates.iter().map(|m| m.id).collect();
        picks.extend(
            parse_reply(&reply, &allowed)?
                .into_iter()
                .map(|(id, why)| Retirement {
                    id,
                    why,
                    by: "model",
                }),
        );
    }
    // Deduplicate retire ids and prioritize deterministic rule retirements (oldest first) before model picks.
    let mut seen_retire = HashSet::new();
    picks.retain(|r| seen_retire.insert(r.id));
    picks.sort_by_key(|r| (usize::from(r.by != "rule"), r.id));
    Ok(RetireReview {
        picks,
        review,
        usage,
        next_cursor,
    })
}

pub(super) fn apply_retirements<'a>(
    run: &Run<'_>,
    live_len: usize,
    picks: &'a [Retirement],
    merge_sources: usize,
    next: Cursors,
    merge_completed: bool,
) -> Result<Applied<'a>> {
    let cap = (live_len * CAP_PERCENT / 100).max(1);
    let over_cap = picks.len() + merge_sources > cap;
    let limit = if run.dry_run { 0 } else { picks.len().min(cap) };
    let (selected, deferred) = picks.split_at(limit);
    let mut retired = Vec::new();
    if !selected.is_empty() {
        let mut w = crate::app::open(run.db, true)?;
        let project_scope = format!("{PUBLIC_MEMORY} AND {MEMORY_SCOPE} NOT IN ('global','user')");
        // forget owns its write transaction. A connection-local trigger checks the source
        // it resolved from the chunk id in that same transaction, before changing status.
        const INELIGIBLE: &str = "memory is no longer eligible for cleaning";
        w.execute_batch(&format!(
            "CREATE TEMP TRIGGER clean_retire_guard BEFORE UPDATE OF status ON main.sources
             WHEN NEW.status='deleted' AND (OLD.status<>'indexed' OR NOT EXISTS (
                 SELECT 1 FROM memories m WHERE m.source_id=OLD.id AND {project_scope}
             ))
             BEGIN SELECT RAISE(ABORT, '{INELIGIBLE}'); END;"
        ))?;
        let eligible = format!(
            "SELECT EXISTS(SELECT 1 FROM chunks c JOIN sources s ON s.id=c.source_id
             JOIN memories m ON m.source_id=s.id
             WHERE c.id=?1 AND s.status='indexed' AND {project_scope})"
        );
        for r in selected {
            if !w
                .prepare_cached(&eligible)?
                .query_row([r.id], |row| row.get::<_, bool>(0))?
            {
                continue;
            }
            match crate::memory::forget(&mut w, r.id) {
                Ok(_) => retired.push(r),
                Err(e)
                    if matches!(
                        e.downcast_ref::<rusqlite::Error>(),
                        Some(rusqlite::Error::SqliteFailure(code, Some(message)))
                            if code.extended_code.get() == rusqlite::ffi::SQLITE_CONSTRAINT_TRIGGER
                                && message == INELIGIBLE
                    ) => {}
                Err(e) => return Err(e),
            }
        }
    }
    let save_review = !run.dry_run && run.passes.retire;
    let save_merge = run.passes.merge && (!run.dry_run || merge_completed);
    if save_review || save_merge {
        let _lock = lock_clean_state(run.state)?;
        footnote_core::no_links(&file(run.state))?;
        let mut st = read_state(run.state);
        if save_review {
            st["review_cursor"] = json!(next.review);
        }
        if save_merge {
            st["merge_cursor"] = json!(next.merge);
        }
        write_state(run.state, &st)?;
    }
    Ok(Applied {
        cap,
        over_cap,
        retired,
        deferred,
    })
}

#[must_use]
pub(super) fn build_report(
    run: &Run<'_>,
    live: &[Memory],
    review: &RetireReview,
    merging: Option<&MergeReview>,
    applied: &Applied<'_>,
    next: Cursors,
    stale_anchors: &Value,
) -> Value {
    let by_id: HashMap<i64, &Memory> = live.iter().map(|m| (m.id, m)).collect();
    let describe = |r: &Retirement| {
        let m = by_id[&r.id];
        json!({"id": r.id, "kind": m.kind, "scope": m.scope, "reason": r.why, "by": r.by})
    };
    let mut report = json!({
        "dry_run": run.dry_run, "model_review": review.review, "usage": review.usage,
        "live": live.len(), "cap": applied.cap, "over_cap": applied.over_cap,
        "review_cursor": next.review, "merge_cursor": next.merge,
        "retired": applied.retired.iter().copied().map(describe).collect::<Vec<_>>(),
        "would_retire": applied.deferred.iter().map(describe).collect::<Vec<_>>(),
        "stale_anchors": stale_anchors,
        "how": "`footnote memory-restore <id>` brings a retired or merged memory back; `footnote memory-clean --stale-anchors` inspects stale code anchors without deleting memories; `footnote config set memory.clean_days 0` turns the schedule off.",
    });
    if let Some(m) = merging {
        let described: Vec<Value> = m
            .groups
            .iter()
            .enumerate()
            .map(|(i, g)| g.describe(i + 1, &by_id))
            .collect();
        let mut out = json!({"review": m.review, "clusters": m.clusters.len(), "skipped": m.skipped, "usage": m.usage});
        if run.dry_run {
            out["candidates"] = json!(m.clusters); // ids only: the near-duplicate clusters the model is (or would be) shown
        }
        if !run.passes.retire || run.dry_run {
            out["proposed"] = json!(described);
            out["how"] = json!(
                "`footnote memory-clean --merge --approve all` (or group numbers, such as `--approve 1,3`) applies them as listed; a group left out is skipped"
            );
        } else {
            out["pending_approval"] = json!(described.len());
        }
        report["merge"] = out;
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_clean_model_ignores_empty_and_stale_agent_model() {
        let empty = json!({"clean_agent": "claude", "clean_model": ""});
        assert_eq!(select_clean_model(Some("claude"), None, &empty), None);
        let sonnet = json!({"clean_agent": "claude", "clean_model": "sonnet"});
        assert_eq!(select_clean_model(None, None, &sonnet), Some("sonnet"));
        assert_eq!(
            select_clean_model(Some("claude"), None, &sonnet),
            Some("sonnet")
        );
        assert_eq!(select_clean_model(Some("codex"), None, &sonnet), None);
        assert_eq!(
            select_clean_model(Some("codex"), Some("gpt-5-codex"), &sonnet),
            Some("gpt-5-codex")
        );
    }

    #[test]
    fn retire_pass_and_apply_retirements_exclude_legacy_user_scope() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("memory.db");
        let mut c = crate::app::open(&db, true).unwrap();
        let saved = crate::memory::remember(
            &mut c,
            &json!([
                {"kind": "fact", "scope": "alpha", "text": "user plain", "observed_at": "2026-12-01"},
                {"kind": "fact", "scope": "alpha", "text": "user padded", "observed_at": "2026-12-01"},
                {"kind": "fact", "scope": "alpha", "text": "project item", "observed_at": "2026-12-01"},
            ]),
            &[],
            "cli",
        )
        .unwrap();
        let user_id = saved["stored"][0]["id"].as_i64().unwrap();
        let padded_id = saved["stored"][1]["id"].as_i64().unwrap();
        let proj_id = saved["stored"][2]["id"].as_i64().unwrap();
        for (id, raw) in [(user_id, "user"), (padded_id, " User ")] {
            c.execute(
                "UPDATE memories SET scope=?2 WHERE source_id=(SELECT source_id FROM chunks WHERE id=?1)",
                rusqlite::params![id, raw],
            )
            .unwrap();
        }
        drop(c);

        let run = Run {
            db: &db,
            state: dir.path(),
            dry_run: false,
            passes: Passes {
                retire: true,
                merge: false,
            },
            root: None,
            project: None,
            code_db: None,
            skip_model: None,
        };
        let rows = live(&crate::app::open(&db, false).unwrap()).unwrap();
        let seen = std::cell::RefCell::new(String::new());
        let review = retire_pass(&run, &rows, 0, &|prompt| {
            *seen.borrow_mut() = prompt.to_string();
            Ok((json!({"retire": []}).to_string(), Value::Null))
        })
        .unwrap();
        assert!(!seen.borrow().contains("user plain"));
        assert!(!seen.borrow().contains("user padded"));
        assert!(seen.borrow().contains("project item"));
        assert_eq!(review.review, "completed");

        // Even if picks try to target legacy user rows directly, apply_retirements refuses them.
        let picks = [
            Retirement {
                id: user_id,
                why: "test".into(),
                by: "rule",
            },
            Retirement {
                id: padded_id,
                why: "test".into(),
                by: "rule",
            },
            Retirement {
                id: proj_id,
                why: "test".into(),
                by: "rule",
            },
        ];
        let applied = apply_retirements(
            &run,
            100,
            &picks,
            0,
            Cursors {
                review: 0,
                merge: 0,
            },
            false,
        )
        .unwrap();
        let retired_ids: Vec<i64> = applied.retired.iter().map(|r| r.id).collect();
        assert_eq!(retired_ids, [proj_id]);
        let remaining: Vec<i64> = live(&crate::app::open(&db, false).unwrap())
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert!(remaining.contains(&user_id));
        assert!(remaining.contains(&padded_id));
        assert!(!remaining.contains(&proj_id));
    }
}
