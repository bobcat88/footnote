//! Session taint tracking for agent skill reviews (#445).
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::path::Path;

use super::{Provenance, root};

pub(super) const TAINT_FILE: &str = ".tainted-sessions.json";
pub(super) const TAINT_LOCK: &str = ".tainted-sessions.lock";
pub(super) const TAINT_TTL_SECS: u64 = 7 * 86_400;
pub(super) const MAX_TAINTED_SESSIONS: usize = 200;
pub(super) const MAX_SOURCE_LEN: usize = 120;

#[derive(Default, Deserialize, Serialize)]
struct TaintStore {
    sessions: Map<String, Value>,
    #[serde(default)]
    evicted_through_unix: u64,
}

fn load_sessions(path: &Path) -> Result<Option<TaintStore>> {
    match footnote_core::no_links_leaf_meta(path)? {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
        Ok(_) => {}
    }
    let store: TaintStore = serde_json::from_slice(&footnote_core::bounded_read(path)?)
        .context("invalid session trust records")?;
    ensure!(
        store
            .sessions
            .values()
            .all(|v| v["at_unix"].as_u64().is_some() && v["source"].as_str().is_some()),
        "invalid session trust record"
    );
    Ok(Some(store))
}

pub(super) fn clean_taint_source(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_SOURCE_LEN)
        .collect();
    if cleaned.is_empty() {
        "external_tool".into()
    } else {
        cleaned
    }
}

pub(super) fn merge_taint_sources(existing: Option<&str>, new_source: &str) -> String {
    let Some(prev) = existing.map(str::trim).filter(|s| !s.is_empty()) else {
        return new_source.to_string();
    };
    let mut parts: Vec<&str> = prev
        .split(", ")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.iter().any(|p| p.eq_ignore_ascii_case(new_source)) {
        return prev.chars().take(MAX_SOURCE_LEN).collect();
    }
    parts.push(new_source);
    let mut out = String::new();
    for p in parts {
        let sep = if out.is_empty() { "" } else { ", " };
        if out.chars().count() + sep.len() + p.chars().count() <= MAX_SOURCE_LEN {
            out.push_str(sep);
            out.push_str(p);
        } else {
            break;
        }
    }
    if out.is_empty() {
        new_source.to_string()
    } else {
        out
    }
}

/// Record that `session_id` read untrusted external content (for example web fetch/search, an external MCP tool, or a
/// shell download command), so later agent skill edits from that session wait for review (#58).
pub fn mark_session_untrusted(
    state: &Path,
    session_id: &str,
    scope: &str,
    source: &str,
) -> Result<()> {
    mark_session_untrusted_at(state, session_id, scope, source, footnote_core::now_secs())
}

pub(super) fn mark_session_untrusted_at(
    state: &Path,
    session_id: &str,
    scope: &str,
    source: &str,
    now_secs: u64,
) -> Result<()> {
    let Some(sid) = Provenance::clean(Some(session_id)) else {
        return Ok(());
    };
    let dir = root(state);
    footnote_core::state::ensure_private_dir(&dir)?;
    let lock_path = dir.join(TAINT_LOCK);
    let lock = footnote_core::state::open_lock_file(&lock_path)?;
    lock.lock()?;
    let _guard = footnote_core::state::FileUnlockGuard(lock);
    // A link swapped in during the wait must not redirect the writes below.
    footnote_core::no_links(&lock_path)?;
    let path = dir.join(TAINT_FILE);
    let mut store = load_sessions(&path)?.unwrap_or_default();
    store.sessions.retain(|_, v| {
        v["at_unix"]
            .as_u64()
            .is_some_and(|at| now_secs.saturating_sub(at) <= TAINT_TTL_SECS)
    });
    if store.evicted_through_unix > 0
        && now_secs.saturating_sub(store.evicted_through_unix) > TAINT_TTL_SECS
    {
        store.evicted_through_unix = 0;
    }
    let clean_src = clean_taint_source(source);
    let merged = merge_taint_sources(
        store.sessions.get(&sid).and_then(|v| v["source"].as_str()),
        &clean_src,
    );
    let scope_val = Provenance::clean(Some(scope)).unwrap_or_else(|| "global".into());
    let next_seq = store
        .sessions
        .values()
        .filter_map(|v| v["seq"].as_u64())
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    store.sessions.insert(
        sid,
        json!({
            "source": merged,
            "scope": scope_val,
            "at_unix": now_secs,
            "seq": next_seq,
        }),
    );
    if store.sessions.len() > MAX_TAINTED_SESSIONS {
        let mut by_age: Vec<(u64, u64, String)> = store
            .sessions
            .iter()
            .map(|(k, v)| {
                (
                    v["at_unix"].as_u64().unwrap_or(0),
                    v["seq"].as_u64().unwrap_or(0),
                    k.clone(),
                )
            })
            .collect();
        by_age.sort();
        let drop_n = store.sessions.len() - MAX_TAINTED_SESSIONS;
        for (at_unix, _, k) in by_age.into_iter().take(drop_n) {
            store.evicted_through_unix = store.evicted_through_unix.max(at_unix);
            store.sessions.remove(&k);
        }
    }
    let bytes = serde_json::to_vec_pretty(&store)?;
    crate::atomic::write_bytes_atomic(&path, &bytes)?;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SessionReview {
    Untrusted(String),
    Unverified,
}

#[cfg(test)]
pub fn session_untrusted_source(state: &Path, session_id: &str) -> Option<String> {
    match session_review(state, Some(session_id), footnote_core::now_secs()) {
        Some(SessionReview::Untrusted(source)) => Some(source),
        _ => None,
    }
}

// Check session records across scopes, including when the proposing session is unknown.
pub(crate) fn session_review(
    state: &Path,
    session_id: Option<&str>,
    now_secs: u64,
) -> Option<SessionReview> {
    let dir = root(state);
    let path = dir.join(TAINT_FILE);
    let lock_path = dir.join(TAINT_LOCK);
    if footnote_core::no_links(&lock_path).is_err() {
        return Some(SessionReview::Unverified);
    }
    let lock = match footnote_core::state::open_regular_read(&lock_path) {
        Ok(lock) => lock,
        Err(e)
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) =>
        {
            return match load_sessions(&path) {
                Ok(None) => None,
                _ => Some(SessionReview::Unverified),
            };
        }
        Err(_) => return Some(SessionReview::Unverified),
    };
    if lock.lock_shared().is_err() {
        return Some(SessionReview::Unverified);
    }
    let _guard = footnote_core::state::FileUnlockGuard(lock);
    if footnote_core::no_links(&lock_path).is_err() {
        return Some(SessionReview::Unverified);
    }
    let store = match load_sessions(&path) {
        Ok(Some(store)) => store,
        _ => return Some(SessionReview::Unverified),
    };
    let recent = |entry: &Value| {
        entry["at_unix"]
            .as_u64()
            .is_some_and(|at| now_secs.saturating_sub(at) <= TAINT_TTL_SECS)
    };
    let watermark_active = store.evicted_through_unix > 0
        && now_secs.saturating_sub(store.evicted_through_unix) <= TAINT_TTL_SECS;
    if let Some(sid) = Provenance::clean(session_id) {
        if let Some(entry) = store.sessions.get(&sid).filter(|entry| recent(entry)) {
            return Some(SessionReview::Untrusted(clean_taint_source(
                entry["source"].as_str()?,
            )));
        }
        watermark_active.then_some(SessionReview::Unverified)
    } else {
        (store.sessions.values().any(recent) || watermark_active)
            .then_some(SessionReview::Unverified)
    }
}
