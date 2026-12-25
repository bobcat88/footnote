//! The cached Layer 2 estimator read from the routing log.
use super::log::{
    DecisionLookup, LockMode, MAX_LINE_BYTES, any_generation_exists, backup_path, lock_log,
    open_generation,
};
use super::records::{BilledCost, DecisionRecord, OutcomeRecord};
use crate::cache::BoundedCache;
use crate::config::{FileStamp, file_stamp};
use anyhow::Result;
use footnote_fellowship::routing_estimator::{self, Estimator};
use serde::Deserialize;
use std::{
    borrow::Cow,
    collections::HashSet,
    fs::File,
    io::BufReader,
    path::{Path, PathBuf},
};

/// Estimator samples from linked log records (#268). An outcome joins the sample set when it names a task class and
/// the model that ran it; `billed_cost_usd` is the cost, so a record without one is kept but unpriced and skipped by
/// the estimator. Low-confidence outcomes count like any other: the estimator's resolve-rate floor guards them.
#[deprecated(note = "nothing calls it; `read_estimator` streams the log instead")]
#[must_use]
pub fn estimator_samples(
    linked: &[(DecisionRecord, Vec<OutcomeRecord>)],
) -> Vec<routing_estimator::Sample> {
    linked
        .iter()
        .flat_map(|(_, outcomes)| outcomes)
        .filter_map(|o| {
            Some(routing_estimator::Sample {
                task_class: o.task_class.clone()?,
                model: o.model_used.clone()?,
                cost_usd: o.billed.billed_cost_usd,
                retries: o.retries,
                escalations: o.escalations,
                resolved: o.resolved,
            })
        })
        .collect()
}

#[derive(Deserialize)]
struct OutcomeSampleRow<'a> {
    #[serde(borrow)]
    kind: Cow<'a, str>,
    #[serde(borrow)]
    decision_id: Cow<'a, str>,
    #[serde(borrow)]
    model_used: Option<Cow<'a, str>>,
    #[serde(borrow)]
    task_class: Option<Cow<'a, str>>,
    retries: u32,
    escalations: u32,
    billed: BilledCost,
    resolved: bool,
}

pub(super) static ESTIMATOR_CACHE: BoundedCache<PathBuf, ((FileStamp, FileStamp), Estimator)> =
    BoundedCache::new(32);

fn estimator_stamp(path: &Path) -> Result<Option<(FileStamp, FileStamp)>> {
    let live = file_stamp(path)?;
    let backup = file_stamp(&backup_path(path))?;
    let cacheable = live.is_cacheable() && backup.is_cacheable();
    Ok(cacheable.then_some((live, backup)))
}

/// [`Estimator`] over the routing log at `path` and its backup. An absent log gives an empty estimator, which keeps
/// every pick on Layer 1.
pub fn read_estimator(path: &Path) -> Result<Estimator> {
    // Nothing on disk: an empty estimator, never cached, so a log created right after this check is not read under a
    // stale `(missing, missing)` stamp.
    if !any_generation_exists(path)? {
        return Ok(Estimator::default());
    }
    // Shared lock first, then the stamp: writers hold the exclusive lock, so the stamp and the read see the same files.
    let _lock = lock_log(path, LockMode::Shared)?;
    let stamp = estimator_stamp(path)?;
    if let Some(ref st) = stamp
        && let Some(est) = ESTIMATOR_CACHE.get(path, |(s, est)| (s == st).then(|| est.clone()))
    {
        return Ok(est);
    }
    let est = {
        let mut decisions: HashSet<String> = HashSet::new();
        let mut outcomes: Vec<(String, routing_estimator::Sample)> = Vec::new();
        for generation in [backup_path(path), path.to_path_buf()] {
            if let Some(file) = open_generation(&generation)? {
                stream_estimator_generation(file, &mut decisions, &mut outcomes)?;
            }
        }
        Estimator::from_samples_owned(
            outcomes
                .into_iter()
                .filter(|(id, _)| decisions.contains(id))
                .map(|(_, sample)| sample),
        )
    };
    if let Some(st) = stamp {
        ESTIMATOR_CACHE.insert(path.to_path_buf(), (st, est.clone()));
    }
    Ok(est)
}

fn stream_estimator_generation(
    file: File,
    decisions: &mut HashSet<String>,
    outcomes: &mut Vec<(String, routing_estimator::Sample)>,
) -> Result<()> {
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    while crate::state::read_bounded_line(&mut reader, &mut buf, MAX_LINE_BYTES)?.is_some() {
        let Ok(line) = std::str::from_utf8(&buf) else {
            continue;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.contains("\"decision\"")
            && let Ok(head) = serde_json::from_str::<DecisionLookup<'_>>(trimmed)
            && head.kind == "decision"
        {
            decisions.insert(head.decision_id.into_owned());
            continue;
        }
        if trimmed.contains("\"outcome\"")
            && let Ok(row) = serde_json::from_str::<OutcomeSampleRow<'_>>(trimmed)
            && row.kind == "outcome"
            && let (Some(task_class), Some(model_used)) = (row.task_class, row.model_used)
        {
            outcomes.push((
                row.decision_id.into_owned(),
                routing_estimator::Sample {
                    task_class: task_class.into_owned(),
                    model: model_used.into_owned(),
                    cost_usd: row.billed.billed_cost_usd,
                    retries: row.retries,
                    escalations: row.escalations,
                    resolved: row.resolved,
                },
            ));
        }
    }
    Ok(())
}
