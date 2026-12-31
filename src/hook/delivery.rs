use super::{
    Event, Session,
    budget::{AllocatedTurn, TurnAllocator},
    pre_tool::IMPACT_SHOWN_CAP,
};
use crate::session_context::{Binding, Delivery};
use anyhow::Result;
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
};

pub(super) fn safe_session_id(id: &str) -> String {
    let is_clean = id.len() <= 100
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if is_clean {
        return id.to_string();
    }
    let prefix: String = id
        .chars()
        .take(83)
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let digest = footnote_core::hash(id.as_bytes());
    let hex16 = &digest[..16];
    format!("{prefix}-{hex16}")
}

pub(super) fn session_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{}.json", safe_session_id(id)))
}

pub(super) fn session_lock_path(path: &Path) -> PathBuf {
    path.with_extension("lock")
}

pub(crate) fn load_shared_delivery(
    db: &Path,
    binding: &Binding,
    project: Option<&str>,
) -> Option<Delivery> {
    let dir = crate::state::state_dir().ok()?.join("memory-hook");
    load_shared_delivery_in(&dir, db, binding, project)
}

pub(super) fn load_shared_delivery_in(
    dir: &Path,
    db: &Path,
    binding: &Binding,
    project: Option<&str>,
) -> Option<Delivery> {
    if project.is_some_and(|p| !binding.for_project(p)) {
        return None;
    }
    if binding.is_process() {
        return crate::session_context::load_process_delivery(dir, binding, db);
    }
    if crate::session_context::encrypted_store(db) {
        crate::session_context::scrub_legacy_process_files(dir);
    }
    let session = binding.session()?;
    let path = session_path(dir, session);
    let _lock = crate::session_context::lock_file_shared_if_exists(&session_lock_path(&path));
    let state: Session = serde_json::from_slice(&footnote_core::bounded_read(&path).ok()?).ok()?;
    state.delivery.filter(|d| d.matches(binding, db))
}

/// Persist complete, SQLite-verified project memories returned by MCP into the shared
/// shown-log so subsequent hooks and MCP calls in the same session do not repeat them (#60).
pub(crate) fn record_mcp_shown(db: &Path, binding: &Binding, items: &[(i64, String, String)]) {
    if items.is_empty() {
        return;
    }
    let Ok(dir) = crate::state::state_dir().map(|s| s.join("memory-hook")) else {
        return;
    };
    record_mcp_shown_in(&dir, db, binding, items);
}

pub(super) fn record_mcp_shown_in(
    dir: &Path,
    db: &Path,
    binding: &Binding,
    items: &[(i64, String, String)],
) {
    if items.is_empty() || crate::state::ensure_private_dir(dir).is_err() {
        return;
    }
    if binding.is_process() {
        let _ = crate::session_context::update_process_delivery(dir, binding, db, |delivery| {
            let mut changed = false;
            for (id, scope, text) in items {
                changed |= delivery.note_verified(*id, scope, text);
            }
            changed
        });
        return;
    }
    let Some(session) = binding.session() else {
        return;
    };
    let path = session_path(dir, session);
    let Ok(_lock) = crate::session_context::lock_file_exclusive(&session_lock_path(&path)) else {
        return;
    };
    let Ok(mut st) = load_session_unlocked(&path) else {
        return;
    };
    let mut delivery = match st.delivery.take() {
        Some(d) if d.matches(binding, db) => d,
        _ => match Delivery::new_for_session(binding, db, session) {
            Some(mut d) => {
                d.set_reset_epoch(st.reset_epoch);
                d
            }
            None => return,
        },
    };
    let mut changed = false;
    for (id, scope, text) in items {
        if delivery.note_verified(*id, scope, text) {
            changed = true;
            if !st.shown.contains(id) {
                st.shown.push(*id);
            }
        }
    }
    st.delivery = Some(delivery);
    if changed {
        let _ = write_session_unlocked(dir, &path, &st);
    }
}

/// Synchronizes hook shown state with the shared session-context delivery store (either
/// explicit `FOOTNOTE_CONTEXT_SESSION_FILE` or automatic parent-process join key).
pub(super) struct SharedDeliverySync {
    pub(super) bindings: Vec<(Binding, u64)>,
    pub(super) delta: Option<Delivery>,
    pub(super) session: String,
    pub(super) reset: bool,
    pub(super) clear_delivery: bool,
}

impl SharedDeliverySync {
    pub(super) fn open(
        dir: &Path,
        st: &mut Session,
        e: &Event,
        project: &str,
        db: &Path,
        reset: bool,
    ) -> Self {
        let bindings = Binding::for_hook(&e.session, project, Path::new(&e.cwd));
        Self::open_with_bindings(dir, st, bindings, &e.session, db, reset)
    }

    pub(super) fn open_with_bindings(
        dir: &Path,
        st: &mut Session,
        raw_bindings: Vec<Binding>,
        session: &str,
        db: &Path,
        reset: bool,
    ) -> Self {
        let Some(primary) = raw_bindings.first() else {
            let clear_delivery = reset || Binding::has_explicit_env();
            if clear_delivery {
                st.delivery = None;
            }
            return Self {
                bindings: Vec::new(),
                delta: None,
                session: session.to_string(),
                reset,
                clear_delivery,
            };
        };
        if !primary.is_process() {
            let mut observed_epoch = 0;
            if reset {
                st.delivery = None;
            } else if let Some(d) = st.delivery.as_ref().filter(|d| d.matches(primary, db)) {
                observed_epoch = d.reset_epoch();
                for id in d.shown_ids() {
                    if !st.shown.contains(&id) {
                        st.shown.push(id);
                    }
                }
                for site in d.shown_docs() {
                    if !st.docs_shown.iter().any(|s| s.eq_ignore_ascii_case(site)) {
                        st.docs_shown.push(site.to_string());
                    }
                }
            }
            let delta = Delivery::new_for_session(primary, db, session);
            return Self {
                bindings: raw_bindings
                    .into_iter()
                    .map(|b| (b, observed_epoch))
                    .collect(),
                delta,
                session: session.to_string(),
                reset,
                clear_delivery: false,
            };
        }
        // Process-bound fallback: merge any MCP/hook deliveries for this hook session.
        let mut bindings = Vec::with_capacity(raw_bindings.len());
        for b in raw_bindings {
            // A reset drops what is on disk and reads its epoch under the writer's lock.
            let existing = (!reset)
                .then(|| crate::session_context::load_process_delivery(dir, &b, db))
                .flatten();
            let observed_epoch = existing.as_ref().map_or(0, Delivery::reset_epoch);
            if let Some(existing) = existing
                && existing.belongs_to_hook_session(session)
            {
                for id in existing.shown_ids() {
                    if !st.shown.contains(&id) {
                        st.shown.push(id);
                    }
                }
                for site in existing.shown_docs() {
                    if !st.docs_shown.iter().any(|s| s.eq_ignore_ascii_case(site)) {
                        st.docs_shown.push(site.to_string());
                    }
                }
            }
            bindings.push((b, observed_epoch));
        }
        let delta = Delivery::new_for_session(&bindings[0].0, db, session);
        Self {
            bindings,
            delta,
            session: session.to_string(),
            reset,
            clear_delivery: false,
        }
    }

    /// A commit for a prompt with no memory to deliver: it keeps the turn accounting without looking up the agent
    /// process or reading its delivery records, and leaves the session's delivery as it is on disk.
    pub(super) fn deferred(session: &str) -> Self {
        Self {
            bindings: Vec::new(),
            delta: None,
            session: session.to_string(),
            reset: false,
            clear_delivery: false,
        }
    }

    pub(super) fn note(&mut self, hit: &Value, delivered: &str) {
        if let Some(d) = self.delta.as_mut() {
            d.note(hit, delivered);
        }
    }

    pub(super) fn commit_and_save(
        self,
        dir: &Path,
        path: &Path,
        st: &mut Session,
        db: &Path,
    ) -> Result<()> {
        let Some((primary, observed_epoch)) = self.bindings.first() else {
            let _lock = crate::session_context::lock_file_exclusive(&session_lock_path(path))?;
            let disk = if path.try_exists()? {
                Some(load_session_unlocked(path)?)
            } else {
                None
            };
            if self.reset {
                st.reset_epoch = disk.as_ref().map_or(1, |d| d.reset_epoch.saturating_add(1));
                if let Some(d) = &disk {
                    st.turns = st.turns.max(d.turns);
                    st.steps = st.steps.max(d.steps);
                }
                st.delivery = None;
                st.turn_key = None;
                st.turn_emitted_bytes = 0;
                st.turn_epoch = 0;
            } else if let Some(disk) = disk {
                if st.reset_epoch < disk.reset_epoch {
                    adopt_post_reset_session_fields(st, &disk);
                } else {
                    merge_session_shown_lists(st, &disk.shown, &disk.docs_shown);
                    st.reset_epoch = st.reset_epoch.max(disk.reset_epoch);
                    if disk.turn_epoch > st.turn_epoch || disk.turns > st.turns {
                        st.turn_key = disk.turn_key.clone();
                        st.turn_emitted_bytes = disk.turn_emitted_bytes;
                        st.turn_epoch = disk.turn_epoch;
                    }
                    merge_concurrent_session_fields(st, &disk);
                }
                st.delivery = if self.clear_delivery {
                    None
                } else {
                    disk.delivery
                };
            } else if self.clear_delivery {
                st.delivery = None;
            }
            return write_session_unlocked(dir, path, st);
        };
        if !primary.is_process() {
            let _lock = crate::session_context::lock_file_exclusive(&session_lock_path(path))?;
            let mut disk = if path.try_exists()? {
                Some(load_session_unlocked(path)?)
            } else {
                None
            };
            if self.reset {
                let prev_epoch = disk.as_ref().map_or(0, |s| {
                    s.reset_epoch.max(
                        s.delivery
                            .as_ref()
                            .filter(|d| d.matches(primary, db))
                            .map_or(0, Delivery::reset_epoch),
                    )
                });
                let next_epoch = prev_epoch.saturating_add(1);
                if let Some(d) = &disk {
                    st.turns = st.turns.max(d.turns);
                    st.steps = st.steps.max(d.steps);
                }
                st.reset_epoch = next_epoch;
                st.turn_key = None;
                st.turn_emitted_bytes = 0;
                st.turn_epoch = 0;
                st.delivery = self.delta.map(|mut d| {
                    d.set_reset_epoch(next_epoch);
                    d
                });
            } else {
                let disk_epoch = disk.as_ref().map_or(0, |s| s.reset_epoch);
                let disk_delivery = disk
                    .as_mut()
                    .and_then(|s| s.delivery.take().filter(|d| d.matches(primary, db)));
                let current_epoch =
                    disk_epoch.max(disk_delivery.as_ref().map_or(0, Delivery::reset_epoch));
                let observed_session_epoch = st.reset_epoch.max(*observed_epoch);
                if disk.is_some() && observed_session_epoch < current_epoch {
                    if let Some(disk_st) = disk {
                        adopt_post_reset_session_fields(st, &disk_st);
                    }
                    st.reset_epoch = current_epoch;
                    st.delivery = disk_delivery;
                } else {
                    st.reset_epoch = current_epoch;
                    let merged_delivery = match disk_delivery {
                        Some(mut current) => {
                            if let Some(delta) = &self.delta {
                                current.merge_from(delta);
                            }
                            current.set_reset_epoch(current_epoch);
                            Some(current)
                        }
                        None => self.delta.map(|mut d| {
                            d.set_reset_epoch(current_epoch);
                            d
                        }),
                    };
                    if let Some(disk_st) = disk {
                        merge_session_shown_lists(st, &disk_st.shown, &disk_st.docs_shown);
                        if disk_st.turn_epoch > st.turn_epoch || disk_st.turns > st.turns {
                            st.turn_key = disk_st.turn_key.clone();
                            st.turn_emitted_bytes = disk_st.turn_emitted_bytes;
                            st.turn_epoch = disk_st.turn_epoch;
                        }
                        merge_concurrent_session_fields(st, &disk_st);
                    }
                    if let Some(ref delivery) = merged_delivery {
                        merge_delivery_into_session(st, delivery);
                    }
                    st.delivery = merged_delivery;
                }
            }
            return write_session_unlocked(dir, path, st);
        }

        if let Some(delta) = &self.delta {
            for (b, observed_epoch) in &self.bindings {
                if let Some(mut copy) = Delivery::new_for_session(b, db, &self.session) {
                    copy.merge_from(delta);
                    copy.set_session(&self.session);
                    if self.reset {
                        crate::session_context::reset_process_delivery(dir, b, db, &copy)?;
                    } else {
                        copy.set_reset_epoch(*observed_epoch);
                        let _ = crate::session_context::save_process_delivery(dir, b, db, &copy);
                    }
                }
            }
        }
        if self.reset && self.delta.is_some() {
            crate::session_context::prune_process_files(dir);
        }

        let _lock = crate::session_context::lock_file_exclusive(&session_lock_path(path))?;
        let disk = if path.try_exists()? {
            Some(load_session_unlocked(path)?)
        } else {
            None
        };
        if self.reset {
            st.reset_epoch = disk.as_ref().map_or(1, |d| d.reset_epoch.saturating_add(1));
            if let Some(d) = &disk {
                st.turns = st.turns.max(d.turns);
                st.steps = st.steps.max(d.steps);
            }
            st.turn_key = None;
            st.turn_emitted_bytes = 0;
            st.turn_epoch = 0;
        } else if let Some(disk) = disk {
            if st.reset_epoch < disk.reset_epoch {
                adopt_post_reset_session_fields(st, &disk);
                st.delivery = disk.delivery;
            } else {
                merge_session_shown_lists(st, &disk.shown, &disk.docs_shown);
                st.reset_epoch = st.reset_epoch.max(disk.reset_epoch);
                if disk.turn_epoch > st.turn_epoch || disk.turns > st.turns {
                    st.turn_key = disk.turn_key.clone();
                    st.turn_emitted_bytes = disk.turn_emitted_bytes;
                    st.turn_epoch = disk.turn_epoch;
                }
                merge_concurrent_session_fields(st, &disk);
            }
        }
        write_session_unlocked(dir, path, st)
    }

    #[allow(clippy::too_many_arguments)]
    #[cfg_attr(not(feature = "library"), allow(unused_variables))]
    pub(super) fn allocate_and_commit(
        mut self,
        dir: &Path,
        path: &Path,
        st: &mut Session,
        db: &Path,
        intent: &TurnIntent,
        turn_ceiling: usize,
        event_cap: usize,
        alloc: TurnAllocator,
        doc_hint_sites: &[String],
        save_on_empty: bool,
        on_allocated: impl FnOnce(&mut Session, &AllocatedTurn),
    ) -> Result<AllocatedTurn> {
        let primary = self.bindings.first().map(|(b, obs)| (b, *obs));
        let is_process = primary.is_some_and(|(b, _)| b.is_process());
        let allocated = {
            let _lock = crate::session_context::lock_file_exclusive(&session_lock_path(path))?;
            let mut disk = if path.try_exists()? {
                Some(load_session_unlocked(path)?)
            } else {
                None
            };
            let resolved = resolve_turn_state(disk.as_ref(), intent, turn_ceiling, event_cap);
            let disk_epoch = disk.as_ref().map_or(0, |s| s.reset_epoch);
            let disk_file_delivery = if let Some((b, _)) = primary.filter(|(b, _)| !b.is_process())
            {
                disk.as_mut()
                    .and_then(|s| s.delivery.take().filter(|d| d.matches(b, db)))
            } else {
                None
            };
            let current_reset_epoch =
                disk_epoch.max(disk_file_delivery.as_ref().map_or(0, Delivery::reset_epoch));
            let observed_reset_epoch = match primary {
                Some((b, obs)) if !b.is_process() => st.reset_epoch.max(obs),
                _ => st.reset_epoch,
            };
            let reset_stale = disk.is_some() && observed_reset_epoch < current_reset_epoch;
            if resolved.stale || reset_stale {
                return Ok(AllocatedTurn::empty());
            }

            let mut exclude_ids: Vec<i64> = st.shown.clone();
            if let Some(d) = disk.as_ref() {
                for &id in &d.shown {
                    if !exclude_ids.contains(&id) {
                        exclude_ids.push(id);
                    }
                }
            }
            if let Some(d) = disk_file_delivery.as_ref() {
                for id in d.shown_ids() {
                    if !exclude_ids.contains(&id) {
                        exclude_ids.push(id);
                    }
                }
            }

            #[cfg(feature = "library")]
            let skip_doc_hints = !doc_hint_sites.is_empty()
                && doc_hint_sites.iter().all(|site| {
                    st.docs_shown.iter().any(|s| s.eq_ignore_ascii_case(site))
                        || disk.as_ref().is_some_and(|d| {
                            d.docs_shown.iter().any(|s| s.eq_ignore_ascii_case(site))
                        })
                        || disk_file_delivery
                            .as_ref()
                            .is_some_and(|d| d.shown_docs().any(|s| s.eq_ignore_ascii_case(site)))
                });
            #[cfg(not(feature = "library"))]
            let skip_doc_hints = false;
            let skip_guardrail = !st.guardrail_shown.is_empty()
                || disk.as_ref().is_some_and(|d| !d.guardrail_shown.is_empty());
            let mut exclude_block_keys: Vec<String> = st.impact_shown.clone();
            if let Some(d) = disk.as_ref() {
                for key in &d.impact_shown {
                    if !exclude_block_keys.contains(key) {
                        exclude_block_keys.push(key.clone());
                    }
                }
            }

            let allocated = alloc.allocate_with_budget_excluding_blocks(
                resolved.effective_budget,
                &exclude_ids,
                skip_doc_hints,
                skip_guardrail,
                &exclude_block_keys,
            );
            if allocated.text.is_empty() && !save_on_empty {
                return Ok(allocated);
            }

            let is_turn_event = matches!(intent, TurnIntent::TurnEvent { .. });
            let preserved_delivery = disk.as_mut().and_then(|d| d.delivery.take());
            if is_turn_event && let Some(disk_st) = disk.take() {
                let prev_turns = st.turns;
                let prev_steps = st.steps;
                let prev_subagent = st.subagent;
                *st = disk_st;
                st.turns = st.turns.max(prev_turns);
                st.steps = st.steps.max(prev_steps);
                st.subagent |= prev_subagent;
            }

            for (_, m, delivered) in &allocated.memories {
                if let Some(id) = m["id"].as_i64()
                    && !st.shown.contains(&id)
                {
                    st.shown.push(id);
                }
                if let Some(d) = self.delta.as_mut() {
                    d.note(m, delivered);
                }
            }
            #[cfg(feature = "library")]
            if allocated.doc_hints_selected {
                for site in doc_hint_sites {
                    if !st.docs_shown.iter().any(|s| s.eq_ignore_ascii_case(site)) {
                        st.docs_shown.push(site.clone());
                    }
                    if let Some(d) = self.delta.as_mut() {
                        d.note_doc(site);
                    }
                }
            }
            on_allocated(st, &allocated);
            for &id in &allocated.guardrail_cued_ids {
                if !st.guardrail_shown.contains(&id) {
                    st.guardrail_shown.push(id);
                }
            }

            st.turn_key = resolved.next_key;
            st.turn_epoch = resolved.next_turn_epoch;
            st.turn_emitted_bytes = resolved
                .already_emitted
                .saturating_add(allocated.text.len() as u64);

            if !is_turn_event && let Some(ref disk_st) = disk {
                merge_session_shown_lists(st, &disk_st.shown, &disk_st.docs_shown);
                merge_concurrent_session_fields(st, disk_st);
            }
            st.reset_epoch = st.reset_epoch.max(current_reset_epoch);

            match primary {
                None => {
                    st.delivery = if self.clear_delivery {
                        None
                    } else {
                        preserved_delivery
                    };
                }
                Some((b, _)) if !b.is_process() => {
                    let merged_delivery = match disk_file_delivery {
                        Some(mut current) => {
                            if let Some(delta) = &self.delta {
                                current.merge_from(delta);
                            }
                            current.set_reset_epoch(current_reset_epoch);
                            Some(current)
                        }
                        None => self.delta.take().map(|mut d| {
                            d.set_reset_epoch(current_reset_epoch);
                            d
                        }),
                    };
                    if let Some(ref delivery) = merged_delivery {
                        merge_delivery_into_session(st, delivery);
                    }
                    st.delivery = merged_delivery;
                }
                Some(_) => {
                    st.delivery = preserved_delivery;
                }
            }
            write_session_unlocked(dir, path, st)?;
            allocated
        };

        #[cfg(feature = "library")]
        let doc_hints_selected = allocated.doc_hints_selected;
        #[cfg(not(feature = "library"))]
        let doc_hints_selected = false;

        if is_process
            && (!allocated.memories.is_empty() || doc_hints_selected)
            && let Some(delta) = &self.delta
        {
            for (b, observed_epoch) in &self.bindings {
                if let Some(mut copy) = Delivery::new_for_session(b, db, &self.session) {
                    copy.merge_from(delta);
                    copy.set_session(&self.session);
                    copy.set_reset_epoch(*observed_epoch);
                    let _ = crate::session_context::save_process_delivery(dir, b, db, &copy);
                }
            }
        }
        Ok(allocated)
    }
}

#[derive(Clone, Debug)]
pub(super) enum TurnIntent {
    /// New prompt turn (`UserPromptSubmit`, or new-turn `PreInvocation`).
    PromptStart {
        key: Option<String>,
        observed_reset_epoch: u64,
        observed_turns: u64,
    },
    /// In-turn event (`PreToolUse`, `PostToolUse`, `PostToolUseFailure`, or same-turn `PreInvocation`).
    TurnEvent {
        key: Option<String>,
        observed_reset_epoch: u64,
        observed_turn_epoch: u64,
        observed_turns: u64,
    },
}

impl TurnIntent {
    pub(super) fn from_tool_event(e: &Event, st: &Session) -> Self {
        Self::TurnEvent {
            key: e.turn_key.clone(),
            observed_reset_epoch: st.reset_epoch,
            observed_turn_epoch: st.turn_epoch,
            observed_turns: st.turns,
        }
    }
}

pub(super) struct ResolvedTurn {
    pub(super) stale: bool,
    pub(super) effective_budget: usize,
    pub(super) already_emitted: u64,
    pub(super) next_key: Option<String>,
    pub(super) next_turn_epoch: u64,
}

pub(super) fn resolve_turn_state(
    disk: Option<&Session>,
    intent: &TurnIntent,
    ceiling: usize,
    event_cap: usize,
) -> ResolvedTurn {
    let (d_reset, d_epoch, d_turns, d_key, d_emitted) = match disk {
        Some(d) => (
            d.reset_epoch,
            d.turn_epoch,
            d.turns,
            d.turn_key.clone(),
            d.turn_emitted_bytes,
        ),
        None => (0, 0, 0, None, 0),
    };
    let (stale, already_emitted, next_key, next_turn_epoch) = match intent {
        TurnIntent::PromptStart {
            key,
            observed_reset_epoch,
            observed_turns,
        } => {
            if disk.is_some() && *observed_reset_epoch < d_reset {
                (true, 0, None, d_epoch)
            } else if key.is_some() && d_key.as_deref() == key.as_deref() {
                (false, d_emitted, d_key, d_epoch)
            } else if disk.is_some() && *observed_turns < d_turns {
                (true, 0, None, d_epoch)
            } else {
                let next_epoch = if d_emitted > 0 || d_key.is_some() {
                    d_epoch.saturating_add(1)
                } else {
                    d_epoch
                };
                (false, 0, key.clone(), next_epoch)
            }
        }
        TurnIntent::TurnEvent {
            key,
            observed_reset_epoch,
            observed_turn_epoch,
            observed_turns,
        } => {
            if disk.is_some() && *observed_reset_epoch < d_reset {
                (true, 0, None, d_epoch)
            } else if key.is_some() && d_key.as_deref() == key.as_deref() {
                (false, d_emitted, d_key, d_epoch)
            } else if disk.is_some()
                && (*observed_turns < d_turns || *observed_turn_epoch < d_epoch)
            {
                (true, 0, None, d_epoch)
            } else {
                match (key, d_key) {
                    (Some(k), Some(_prev)) => {
                        (false, 0, Some(k.clone()), d_epoch.saturating_add(1))
                    }
                    (Some(k), None) => (false, d_emitted, Some(k.clone()), d_epoch),
                    (None, existing) => (false, d_emitted, existing, d_epoch),
                }
            }
        }
    };
    let effective_budget = if stale {
        0
    } else {
        let remaining =
            ceiling.saturating_sub(usize::try_from(already_emitted).unwrap_or(usize::MAX));
        event_cap.min(remaining)
    };
    ResolvedTurn {
        stale,
        effective_budget,
        already_emitted,
        next_key,
        next_turn_epoch,
    }
}

/// Add impact line hashes not yet in `into`, keeping the newest `IMPACT_SHOWN_CAP` (#417).
pub(super) fn merge_impact_shown(into: &mut Vec<String>, keys: &[String]) {
    for key in keys {
        if !into.contains(key) {
            into.push(key.clone());
        }
    }
    let excess = into.len().saturating_sub(IMPACT_SHOWN_CAP);
    into.drain(..excess);
}

pub(super) fn merge_session_shown_lists(st: &mut Session, shown: &[i64], docs_shown: &[String]) {
    for &id in shown {
        if !st.shown.contains(&id) {
            st.shown.push(id);
        }
    }
    for site in docs_shown {
        if !st.docs_shown.iter().any(|s| s.eq_ignore_ascii_case(site)) {
            st.docs_shown.push(site.clone());
        }
    }
}

pub(super) fn merge_delivery_into_session(st: &mut Session, delivery: &Delivery) {
    for id in delivery.shown_ids() {
        if !st.shown.contains(&id) {
            st.shown.push(id);
        }
    }
    for site in delivery.shown_docs() {
        if !st.docs_shown.iter().any(|s| s.eq_ignore_ascii_case(site)) {
            st.docs_shown.push(site.to_string());
        }
    }
}

pub(super) fn write_session_unlocked(dir: &Path, path: &Path, st: &Session) -> Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut temp, st)?;
    crate::session_context::persist_temp(temp, path)
}

fn merge_concurrent_session_fields(st: &mut Session, disk: &Session) {
    for skill in &disk.skills_shown {
        if !st.skills_shown.contains(skill) {
            st.skills_shown.push(skill.clone());
        }
    }
    merge_impact_shown(&mut st.impact_shown, &disk.impact_shown);
    for &id in &disk.guardrail_shown {
        if !st.guardrail_shown.contains(&id) {
            st.guardrail_shown.push(id);
        }
    }
    st.turns = st.turns.max(disk.turns);
    st.steps = st.steps.max(disk.steps);
    if st.branch_hash.is_none() {
        st.branch_hash = disk.branch_hash.clone();
    }
}

fn adopt_post_reset_session_fields(st: &mut Session, disk: &Session) {
    st.shown = disk.shown.clone();
    st.docs_shown = disk.docs_shown.clone();
    st.skills_shown = disk.skills_shown.clone();
    st.impact_shown = disk.impact_shown.clone();
    st.guardrail_shown = disk.guardrail_shown.clone();
    st.handoff_asked = disk.handoff_asked;
    st.diff_slice_shown = disk.diff_slice_shown;
    st.idle_handoff_due = disk.idle_handoff_due;
    st.save_signal = disk.save_signal;
    st.turn_prompt_hash = disk.turn_prompt_hash.clone();
    st.turns = st.turns.max(disk.turns);
    st.steps = st.steps.max(disk.steps);
    st.turn_key = disk.turn_key.clone();
    st.turn_emitted_bytes = disk.turn_emitted_bytes;
    st.turn_epoch = disk.turn_epoch;
    st.reset_epoch = disk.reset_epoch;
    if disk.branch_hash.is_some() {
        st.branch_hash = disk.branch_hash.clone();
    }
}

fn save_session_with(
    dir: &Path,
    path: &Path,
    st: &mut Session,
    observed_reset_epoch: Option<u64>,
    on_same_epoch: impl FnOnce(&mut Session, &Session),
    on_new_file: impl FnOnce(&mut Session),
) -> Result<()> {
    let _lock = crate::session_context::lock_file_exclusive(&session_lock_path(path))?;
    if path.try_exists()? {
        let disk = load_session_unlocked(path)?;
        st.delivery = disk.delivery.clone();
        let obs_reset = observed_reset_epoch.unwrap_or(st.reset_epoch);
        if obs_reset < disk.reset_epoch {
            adopt_post_reset_session_fields(st, &disk);
        } else {
            st.shown = disk.shown.clone();
            st.docs_shown = disk.docs_shown.clone();
            st.reset_epoch = disk.reset_epoch;
            on_same_epoch(st, &disk);
            merge_concurrent_session_fields(st, &disk);
        }
    } else {
        on_new_file(st);
    }
    write_session_unlocked(dir, path, st)
}

pub(super) fn save_session_preserving_delivery(
    dir: &Path,
    path: &Path,
    st: &mut Session,
) -> Result<()> {
    save_session_with(
        dir,
        path,
        st,
        None,
        |st, disk| {
            st.turn_key = disk.turn_key.clone();
            st.turn_emitted_bytes = disk.turn_emitted_bytes;
            st.turn_epoch = disk.turn_epoch;
            if disk.branch_hash.is_some() {
                st.branch_hash = disk.branch_hash.clone();
            }
        },
        |_| {},
    )
}

fn save_session_branch_only(
    dir: &Path,
    path: &Path,
    st: &mut Session,
    branch_hash: String,
    overwrite: bool,
) -> Result<()> {
    let _lock = crate::session_context::lock_file_exclusive(&session_lock_path(path))?;
    if path.try_exists()? {
        let mut disk = load_session_unlocked(path)?;
        if overwrite || disk.branch_hash.is_none() {
            disk.branch_hash = Some(branch_hash);
        }
        *st = disk;
    } else {
        st.branch_hash = Some(branch_hash);
    }
    write_session_unlocked(dir, path, st)
}

pub(super) fn save_session_recording_branch(
    dir: &Path,
    path: &Path,
    st: &mut Session,
    branch_hash: String,
) -> Result<()> {
    save_session_branch_only(dir, path, st, branch_hash, true)
}

pub(super) fn save_session_branch_if_unset(
    dir: &Path,
    path: &Path,
    st: &mut Session,
    branch_hash: String,
) -> Result<()> {
    save_session_branch_only(dir, path, st, branch_hash, false)
}

pub(super) fn save_session_ending_turn(
    dir: &Path,
    path: &Path,
    st: &mut Session,
    observed_reset_epoch: u64,
    observed_turn_epoch: u64,
    observed_turns: u64,
) -> Result<()> {
    save_session_with(
        dir,
        path,
        st,
        Some(observed_reset_epoch),
        |st, disk| {
            if disk.branch_hash.is_some() {
                st.branch_hash = disk.branch_hash.clone();
            }
            if observed_turns < disk.turns || observed_turn_epoch < disk.turn_epoch {
                st.turn_prompt_hash = disk.turn_prompt_hash.clone();
                st.save_signal = disk.save_signal;
                st.turn_key = disk.turn_key.clone();
                st.turn_emitted_bytes = disk.turn_emitted_bytes;
                st.turn_epoch = disk.turn_epoch;
            } else {
                let had_turn = disk.turn_emitted_bytes > 0 || disk.turn_key.is_some();
                st.turn_key = None;
                st.turn_emitted_bytes = 0;
                st.turn_epoch = if had_turn {
                    disk.turn_epoch.saturating_add(1)
                } else {
                    disk.turn_epoch
                };
            }
        },
        |st| {
            st.turn_key = None;
            st.turn_emitted_bytes = 0;
        },
    )
}

pub(super) fn load_session_unlocked(path: &Path) -> Result<Session> {
    match fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Session::default()),
        Err(err) => Err(err.into()),
    }
}

pub(super) fn load_session(path: &Path) -> Session {
    let _lock = crate::session_context::lock_file_shared_if_exists(&session_lock_path(path));
    load_session_unlocked(path).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::safe_session_id;

    #[test]
    fn safe_session_id_preserves_clean_uuid() {
        let uuid = "550e8400-e29b-41d4-a716-446655440000";
        assert_eq!(safe_session_id(uuid), uuid);
    }

    #[test]
    fn safe_session_id_prevents_collisions_for_special_chars_and_long_ids() {
        let a = safe_session_id("a.b");
        let b = safe_session_id("a/b");
        assert_ne!(a, b);
        assert!(a.len() <= 100 && b.len() <= 100);

        let shared_prefix = "s".repeat(100);
        let long_a = format!("{shared_prefix}-alpha-1234567890");
        let long_b = format!("{shared_prefix}-bravo-1234567890");
        let safe_a = safe_session_id(&long_a);
        let safe_b = safe_session_id(&long_b);
        assert_ne!(safe_a, safe_b);
        assert!(safe_a.len() <= 100 && safe_b.len() <= 100);
    }
}
