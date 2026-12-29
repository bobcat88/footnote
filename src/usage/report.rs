use super::activity::load_activity_rules;
use super::delta::{
    self, Entry, FORMAT, FileState, Index, LAYOUT, Limit, MAX_SHARD_BYTES, Manifest,
    RETENTION_DAYS, RETENTION_SLACK_DAYS, ShardWrite, file_mtime, read_file_delta, read_shard,
    shard_filename, shard_path, sweep_orphan_shards, write_shard,
};
use super::gain::{hook_decisions, lean_ledger, missed_commands};
use super::parsers::{Parse, antigravity_line, claude_line, codex_line, dsh_line};
use super::pricing::{
    LITELLM_SITE, PRICES, Tokens, bundled_litellm, load_litellm_cache_with_hash_in,
    set_litellm_active,
};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
/// Largest `usage/index.json` read back; a bigger file is ignored and rebuilt.
pub(super) const INDEX_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// Read `usage/index.json` bytes, rejecting links, non-regular files, and files over `max` bytes.
fn read_usage_index_bytes(path: &Path, max: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    footnote_core::no_links(path).ok()?;
    let file = footnote_core::state::open_regular_read(path).ok()?;
    if file.metadata().ok()?.len() > max {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(max.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= max).then_some(bytes)
}

/// Price one session file (#223), Claude Code, Codex, DeepSeek Harness, or Antigravity, found by which reader recognises it:
/// tokens per category, list price, priced and unpriced requests, per model. The benchmark collector calls this instead of copying the price table.
pub fn session(path: &Path) -> Result<Value> {
    let state = crate::state::state_dir().ok();
    session_in(state.as_deref(), path)
}

pub(super) fn session_in(state: Option<&Path>, path: &Path) -> Result<Value> {
    #[cfg(test)]
    let _litellm = super::pricing::LITELLM_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(st) = state {
        set_litellm_active(load_litellm_cache_with_hash_in(st).map(|(c, _)| c));
    }

    let candidates: [(&str, Parse); 4] = [
        ("claude-code", claude_line as Parse),
        ("codex", codex_line),
        ("antigravity", antigravity_line),
        ("deepseek-harness", dsh_line),
    ];
    let mut states: [FileState; 4] = Default::default();
    for st in &mut states {
        delta::record_path_meta(path, st);
    }
    let mut states = states.map(Some);
    let mut winner: Option<(usize, u64)> = None;

    let mut feed_line = |line: &[u8]| {
        if let Some((idx, _)) = winner {
            let parse = candidates[idx].1;
            let agent = candidates[idx].0;
            if let Some(st) = states[idx].as_mut()
                && let Some((date, model, t)) = parse(line, st)
            {
                st.rows
                    .entry(format!("{date}|{agent}|{model}"))
                    .or_default()
                    .add(&t);
            }
            return;
        }
        for (idx, &(agent, parse)) in candidates.iter().enumerate() {
            if let Some(st) = states[idx].as_mut()
                && let Some((date, model, t)) = parse(line, st)
            {
                let first_prompt = t
                    .input
                    .saturating_add(t.cache_read)
                    .saturating_add(t.cache_write_5m)
                    .saturating_add(t.cache_write_1h);
                st.rows
                    .entry(format!("{date}|{agent}|{model}"))
                    .or_default()
                    .add(&t);
                winner = Some((idx, first_prompt));
                for (other, slot) in states.iter_mut().enumerate() {
                    if other != idx {
                        *slot = None;
                    }
                }
                break;
            }
        }
    };

    let truncated = super::transcript::stream_transcript_lines(
        path,
        delta::MAX_ZSTD_SESSION_BYTES,
        delta::MAX_LINE_BYTES,
        &mut feed_line,
    )?;
    anyhow::ensure!(
        !truncated,
        "Zstandard session exceeds the {}-byte decoded size limit",
        delta::MAX_ZSTD_SESSION_BYTES
    );

    let (idx, first_prompt) = winner
        .context("no Claude Code, Codex, Antigravity, or DeepSeek token counts in this file")?;
    let agent = candidates[idx].0;
    let st = states[idx]
        .take()
        .context("winning session state missing")?;

    let (mut totals, mut by_model) = (Tokens::default(), BTreeMap::<String, Tokens>::new());
    for (key, t) in &st.rows {
        totals.add(t);
        by_model
            .entry(key.rsplit('|').next().unwrap_or_default().to_string())
            .or_default()
            .add(t);
    }
    let by_model: Vec<Value> = by_model
        .into_iter()
        .map(|(model, t)| {
            let mut v = serde_json::to_value(t).unwrap_or_default();
            v["model"] = json!(model);
            v
        })
        .collect();
    let rules = state.map(load_activity_rules).unwrap_or_default();
    let activity = rules.classify(&st.meta);
    let (fixed, floor) =
        fixed_overhead_from_first(first_prompt, totals.requests, totals.cache_read);
    Ok(
        json!({"file": path.display().to_string(), "agent": agent, "activity": activity, "prices": PRICES, "totals": totals, "by_model": by_model,
            "fixed_overhead": {"first_prompt_tokens": fixed, "share_of_cache_reads_at_least": floor,
                "note": "the first request's whole prompt: system prompt, tool schemas, CLAUDE.md, skills, hook text and the first message; every later turn reads it again. A resumed session starts larger, so this is only a clean measure on a fresh one."}}),
    )
}

/// The first request's prompt size, and the share of all cache reads that re-reading it every later turn accounts for at
/// least (#238).
pub(super) fn fixed_overhead_from_first(
    prompt: u64,
    requests: u64,
    cache_read: u64,
) -> (Option<u64>, Option<f64>) {
    let floor = (cache_read > 0).then(|| {
        ((prompt as f64 * requests.saturating_sub(1) as f64) / cache_read as f64).min(1.0)
    });
    (Some(prompt), floor.map(|f| (f * 1000.0).round() / 1000.0))
}

pub(crate) fn sessions(agent: &str, dir: &Path) -> Vec<PathBuf> {
    walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| {
            if !e.file_type().is_file() {
                return false;
            }
            let name = e.file_name().to_string_lossy();
            if agent == "antigravity" {
                // Antigravity writes both `transcript.jsonl` and `transcript_full.jsonl` with identical steps; count only `transcript.jsonl`.
                return name == "transcript.jsonl";
            }
            name.ends_with(".jsonl") || name.ends_with(".jsonl.zstd")
        })
        .map(|e| e.into_path())
        .collect()
}

/// Where each agent keeps its sessions: Claude Code under `CLAUDE_CONFIG_DIR` (default `~/.claude`) `/projects`, Codex under
/// `CODEX_HOME` (default `~/.codex`) `/sessions`, DeepSeek Harness under `DSH_HOME` (default `~/.dsh`) `/sessions`, and
/// Antigravity under `GEMINI_HOME` (default `~/.gemini`) `/antigravity*/brain` plus T3 Code's isolated provider roots.
pub(crate) fn sources() -> Vec<(&'static str, PathBuf, Parse)> {
    let home = crate::home::home_dir();
    let dir = |var: &str, default: &str| {
        std::env::var_os(var)
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(default)))
    };
    let mut out: Vec<(&'static str, PathBuf, Parse)> = Vec::new();
    if let Some(d) = dir("CLAUDE_CONFIG_DIR", ".claude") {
        out.push(("claude-code", d.join("projects"), claude_line));
    }
    if let Some(d) = dir("CODEX_HOME", ".codex") {
        out.push(("codex", d.join("sessions"), codex_line));
        // Archiving moves a session here; without it the session drops out of the totals (#238 audit: 83 responses in 7 days).
        out.push(("codex", d.join("archived_sessions"), codex_line));
    }
    if let Some(d) = dir("DSH_HOME", ".dsh") {
        out.push(("deepseek-harness", d.join("sessions"), dsh_line));
    }
    if let Some(d) = dir("GEMINI_HOME", ".gemini") {
        for sub in [
            "antigravity/brain",
            "antigravity-cli/brain",
            "antigravity-ide/brain",
            "antigravity-acp/brain",
        ] {
            let p = d.join(sub);
            if p.is_dir() {
                out.push(("antigravity", p, antigravity_line));
            }
        }
    }
    if let Some(h) = &home {
        let providers = h.join(".t3/userdata/providers/antigravity");
        if let Ok(entries) = std::fs::read_dir(&providers) {
            for entry in entries.flatten() {
                let brain = entry.path().join("antigravity-acp/brain");
                if brain.is_dir() {
                    out.push(("antigravity", brain, antigravity_line));
                }
            }
        }
    }
    out
}

/// Run `f` over `work` on up to 8 threads. One queue, one lock per item taken: each worker owns the item it pops,
/// previous state included, and keeps its own results, so no per-item lock and no copy of a file's state. Results come
/// back in input order, so a caller that merges them (float sums, sample lists) gets the same answer on every run.
pub(crate) fn par_map<T: Send, R: Send>(work: Vec<T>, f: impl Fn(T) -> R + Sync) -> Vec<R> {
    if work.is_empty() {
        return Vec::new();
    }
    let workers = std::thread::available_parallelism()
        .map_or(4, |n| n.get().clamp(2, 8))
        .min(work.len());
    let queue = std::sync::Mutex::new(work.into_iter().enumerate());
    let f = &|(i, item): (usize, T)| (i, f(item));
    let mut out: Vec<(usize, R)> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                s.spawn(|| {
                    let mut mine = Vec::new();
                    loop {
                        let next = queue.lock().ok().and_then(|mut q| q.next());
                        let Some(item) = next else {
                            break;
                        };
                        mine.push(f(item));
                    }
                    mine
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
            .collect()
    });
    out.sort_unstable_by_key(|(i, _)| *i);
    out.into_iter().map(|(_, r)| r).collect()
}

pub fn usage(days: u16) -> Result<Value> {
    let state = crate::state::state_dir()?;
    usage_with_sources(&state, &sources(), days).map(|(v, _)| v)
}

pub(super) fn usage_with_sources(
    state: &Path,
    source_list: &[(&'static str, PathBuf, Parse)],
    days: u16,
) -> Result<(Value, bool)> {
    usage_with_ledger(state, source_list, days, None)
}

/// [`usage_with_sources`] with the Lean ledger the caller already read for the same `days` (`gain --attrib`), so the file
/// is read once; `None` reads it here.
pub(super) fn usage_with_ledger(
    state: &Path,
    source_list: &[(&'static str, PathBuf, Parse)],
    days: u16,
    ledger: Option<&Value>,
) -> Result<(Value, bool)> {
    #[cfg(test)]
    let _litellm = super::pricing::LITELLM_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let started = std::time::Instant::now();
    let litellm = load_litellm_cache_with_hash_in(state);
    let litellm_synced_at = litellm.as_ref().map(|(c, _)| c.synced_at.clone());
    let litellm_ver = litellm
        .as_ref()
        .map(|(c, h)| format!("{}:{h}", c.synced_at));
    set_litellm_active(litellm.map(|(c, _)| c));
    let bundled_synced_at = bundled_litellm().map(|c| c.synced_at.as_str());
    let price_version = match (&litellm_ver, bundled_synced_at) {
        (Some(d), Some(b)) => format!("{PRICES}+litellm:{d}+bundled:{b}"),
        (Some(d), None) => format!("{PRICES}+litellm:{d}"),
        (None, Some(b)) => format!("{PRICES}+bundled:{b}"),
        (None, None) => PRICES.to_string(),
    };
    let usage_dir = state.join("usage");
    let path = usage_dir.join("index.json");
    let files_dir = usage_dir.join("files");
    footnote_core::no_links(&path)?;
    footnote_core::no_links(&files_dir)?;

    let first = (time::OffsetDateTime::now_utc().date()
        - time::Duration::days(i64::from(days) - 1))
    .to_string();
    let retention_days = RETENTION_DAYS.max(u64::from(days).saturating_add(RETENTION_SLACK_DAYS));
    let cutoff = std::time::SystemTime::now()
        .checked_sub(std::time::Duration::from_secs(
            retention_days.saturating_mul(86_400),
        ))
        .unwrap_or(std::time::UNIX_EPOCH);

    let mut manifest = Manifest {
        layout: LAYOUT,
        prices: price_version.clone(),
        format: FORMAT,
        entries: BTreeMap::new(),
    };
    let mut legacy_files: BTreeMap<String, FileState> = BTreeMap::new();
    let mut rebuilt = true;
    if let Some(raw) = read_usage_index_bytes(&path, INDEX_MAX_BYTES)
        && let Ok(parsed) = serde_json::from_slice::<Manifest>(&raw)
        && parsed.prices == price_version
        && parsed.format == FORMAT
    {
        if parsed.layout == LAYOUT {
            manifest = parsed;
            rebuilt = false;
        } else if parsed.layout == 0
            && let Ok(legacy) = serde_json::from_slice::<Index>(&raw)
        {
            legacy_files = legacy.files;
            rebuilt = true;
        }
    }

    if rebuilt {
        footnote_core::state::ensure_private_dir(&files_dir)?;
    }

    struct WorkItem {
        key: String,
        agent: &'static str,
        file: PathBuf,
        parse: Parse,
        existing: Option<Entry>,
        legacy: Option<FileState>,
    }

    let mut prev_entries = std::mem::take(&mut manifest.entries);
    let mut seen_keys = std::collections::BTreeSet::new();
    let mut work: Vec<WorkItem> = Vec::new();
    for &(agent, ref dir, parse) in source_list {
        for file in sessions(agent, dir) {
            let key = file.to_string_lossy().into_owned();
            if seen_keys.insert(key.clone()) {
                let existing = prev_entries.remove(&key);
                let legacy = legacy_files.remove(&key);
                work.push(WorkItem {
                    key,
                    agent,
                    file,
                    parse,
                    existing,
                    legacy,
                });
            }
        }
    }
    // Match the previous BTreeMap aggregation order, including floating-point sums.
    work.sort_by(|a, b| a.key.cmp(&b.key));
    // Any entry left in `prev_entries` was removed on disk.
    let mut remove_keys: Vec<String> = prev_entries.into_keys().collect();
    let mut dropped = remove_keys.len();
    let mut entries_changed = dropped > 0;

    enum WorkerOutcome {
        Kept {
            key: String,
            entry: Entry,
        },
        Read {
            key: String,
            entry: Option<Entry>,
            state: Box<FileState>,
            bytes: u64,
            shard_written: bool,
            shard_oversized: bool,
            entry_changed: bool,
        },
        Aged {
            key: String,
            had_entry: bool,
        },
        Failed {
            key: String,
            existing: Option<Entry>,
            state: Option<Box<FileState>>,
        },
        Fatal(anyhow::Error),
    }

    let (mut files, mut new_bytes, mut shards_written) = (0usize, 0u64, 0usize);
    let mut oversized_keys: HashSet<String> = HashSet::new();
    let mut live_limits: Vec<(String, Limit)> = Vec::new();
    let rules = load_activity_rules(state);
    let mut rows: BTreeMap<(String, String, String), Tokens> = BTreeMap::new();
    let mut by_activity: HashMap<String, Tokens> = HashMap::new();
    {
        let outcomes: Vec<WorkerOutcome> = par_map(work, |item| {
            let WorkItem {
                key,
                agent,
                file,
                parse,
                existing,
                legacy,
            } = item;
            let had_entry = existing.is_some() || legacy.is_some();
            let Ok(meta) = std::fs::metadata(&file) else {
                let prior = existing.as_ref().and_then(|_| {
                    read_shard(&shard_path(&files_dir, &key), &key, &price_version)
                        .ok()
                        .flatten()
                        .map(|(s, _)| Box::new(s))
                });
                return WorkerOutcome::Failed {
                    key,
                    existing,
                    state: prior,
                };
            };
            if meta.modified().ok().is_some_and(|t| t < cutoff) {
                return WorkerOutcome::Aged { key, had_entry };
            }
            let len = meta.len();
            let mtime = file_mtime(&meta);
            if legacy.is_none()
                && let Some(e) = &existing
                && len == e.offset
                && mtime.is_some()
                && mtime == e.mtime_secs.zip(e.mtime_ns)
                && e.newest_date.as_str() < first.as_str()
            {
                return WorkerOutcome::Kept {
                    key,
                    entry: e.clone(),
                };
            }
            let sp = shard_path(&files_dir, &key);
            // The file is exactly as the shard recorded it (same length and modification time, #955): nothing is read
            // from it, so the shard is not rewritten and its bytes need not be hashed to find that out. The bytes are
            // still dropped before `read_file_delta` (#908): only their hash is ever kept.
            let unchanged = legacy.is_none()
                && existing.as_ref().is_some_and(|e| {
                    len == e.offset && mtime.is_some() && mtime == e.mtime_secs.zip(e.mtime_ns)
                });
            let (mut st, prev_hash) = if let Some(leg) = legacy {
                (leg, None)
            } else if existing.is_some() {
                match read_shard(&sp, &key, &price_version) {
                    Ok(Some((s, b))) => (s, (!unchanged).then(|| footnote_core::hash(&b))),
                    Ok(None) => (FileState::default(), None),
                    Err(e) => return WorkerOutcome::Fatal(e),
                }
            } else {
                (FileState::default(), None)
            };
            let (mut bytes, changed) = match read_file_delta(&file, agent, parse, &mut st) {
                Ok(r) => r,
                Err(_) => {
                    let prior = existing.as_ref().and_then(|_| {
                        read_shard(&sp, &key, &price_version)
                            .ok()
                            .flatten()
                            .map(|(s, _)| Box::new(s))
                    });
                    return WorkerOutcome::Failed {
                        key,
                        existing,
                        state: prior,
                    };
                }
            };
            let mut shard_written = false;
            let mut shard_oversized = false;
            if changed || (prev_hash.is_none() && !unchanged) {
                match write_shard(&sp, &key, &price_version, &st, prev_hash.as_deref()) {
                    Ok(ShardWrite::Written) => shard_written = true,
                    Ok(ShardWrite::Unchanged) => {}
                    Ok(ShardWrite::Oversized) => {
                        shard_oversized = true;
                        if std::fs::symlink_metadata(&sp)
                            .is_ok_and(|m| m.is_file() && m.len() > MAX_SHARD_BYTES)
                        {
                            let _ = std::fs::remove_file(&sp);
                        }
                        bytes = bytes.saturating_add(drain_remaining_delta(
                            &file,
                            agent,
                            parse,
                            &mut st,
                            len,
                            delta::MAX_DELTA_BYTES,
                        ));
                    }
                    Err(e) => return WorkerOutcome::Fatal(e),
                }
            }
            let entry = if shard_oversized {
                if prev_hash.is_some() {
                    existing.clone()
                } else {
                    None
                }
            } else {
                Some(Entry::of(&st))
            };
            let entry_changed = existing != entry;
            WorkerOutcome::Read {
                key,
                entry,
                state: Box::new(st),
                bytes,
                shard_written,
                shard_oversized,
                entry_changed,
            }
        });
        for outcome in outcomes {
            let loaded = match outcome {
                WorkerOutcome::Kept { key, entry } => {
                    files += 1;
                    manifest.entries.insert(key, entry);
                    None
                }
                WorkerOutcome::Read {
                    key,
                    entry,
                    state: st,
                    bytes,
                    shard_written,
                    shard_oversized,
                    entry_changed,
                } => {
                    new_bytes += bytes;
                    if shard_written {
                        shards_written += 1;
                    }
                    entries_changed |= entry_changed;
                    files += 1;
                    if shard_oversized {
                        oversized_keys.insert(key.clone());
                        live_limits.extend(st.limits.iter().map(|(k, l)| (k.clone(), *l)));
                    }
                    if let Some(entry) = entry {
                        manifest.entries.insert(key, entry);
                    }
                    Some(st)
                }
                WorkerOutcome::Aged { key, had_entry } => {
                    if had_entry {
                        dropped += 1;
                        entries_changed = true;
                        remove_keys.push(key);
                    }
                    None
                }
                WorkerOutcome::Failed {
                    key,
                    existing,
                    state: st,
                } => {
                    if let (Some(entry), Some(st)) = (existing, st) {
                        files += 1;
                        manifest.entries.insert(key, entry);
                        Some(st)
                    } else {
                        None
                    }
                }
                WorkerOutcome::Fatal(err) => return Err(err),
            };
            if let Some(st) = loaded {
                let activity = rules.classify(&st.meta);
                for (k, t) in &st.rows {
                    let mut p = k.splitn(3, '|');
                    let (date, agent, model) = (
                        p.next().unwrap_or(""),
                        p.next().unwrap_or(""),
                        p.next().unwrap_or(""),
                    );
                    if date >= first.as_str() {
                        rows.entry((date.into(), agent.into(), model.into()))
                            .or_default()
                            .add(t);
                        by_activity.entry(activity.to_string()).or_default().add(t);
                    }
                }
            }
        }
    }

    let manifest_dirty = rebuilt || entries_changed;
    if manifest_dirty {
        crate::atomic::write_bytes_atomic(&path, &serde_json::to_vec(&manifest)?)?;
    }
    for key in &remove_keys {
        let _ = std::fs::remove_file(shard_path(&files_dir, key));
    }
    if rebuilt || dropped > 0 {
        let live_names: std::collections::HashSet<String> =
            manifest.entries.keys().map(|k| shard_filename(k)).collect();
        sweep_orphan_shards(&files_dir, &live_names);
    }
    let dirty = manifest_dirty || shards_written > 0 || dropped > 0;

    let mut totals = Tokens::default();
    let mut by: [HashMap<String, Tokens>; 3] = Default::default();
    let mut by_day_agent: BTreeMap<(String, String), Tokens> = BTreeMap::new();
    for ((date, agent, model), t) in &rows {
        totals.add(t);
        for (i, k) in [date, agent, model].into_iter().enumerate() {
            by[i].entry(k.clone()).or_default().add(t);
        }
        by_day_agent
            .entry((date.clone(), agent.clone()))
            .or_default()
            .add(t);
    }
    let day_agent_list: Vec<Value> = by_day_agent
        .into_iter()
        .map(|((date, agent), t)| {
            let mut o = json!(t);
            o["date"] = json!(date);
            o["agent"] = json!(agent);
            o
        })
        .collect();
    let list = |m: &HashMap<String, Tokens>, name: &str| {
        let mut v: Vec<Value> = m
            .iter()
            .map(|(k, t)| {
                let mut o = json!(t);
                o[name] = json!(k);
                o
            })
            .collect();
        v.sort_by(|a, b| a[name].as_str().cmp(&b[name].as_str()));
        v
    };
    let unpriced: std::collections::BTreeSet<&str> = rows
        .iter()
        .filter(|(_, t)| t.unpriced_requests > 0)
        .map(|((_, _, m), _)| m.as_str())
        .collect();
    #[cfg_attr(not(feature = "memory"), allow(unused_mut))]
    let mut payload = json!({
        "days": days,
        "agents_not_measured": [
            "grok: keeps no token counts on this computer (only a general log)"
        ],
        "note": "dates in UTC; counts only, no prompt or answer text is kept; api_price_usd is what the priced requests would cost at list API prices, not what a subscription pays, and cost_cache_read, cost_cache_write, cost_input and cost_output split it by bucket; unpriced_requests are of models without a price yet",
        "prices": PRICES,
        "price_source": {
            "name": "LiteLLM",
            "url": LITELLM_SITE,
            "synced_at": litellm_synced_at,
            "bundled_at": bundled_synced_at,
            "overrides_date": PRICES,
        },
        "totals": totals,
        "by_day": list(&by[0], "date"),
        "by_day_agent": day_agent_list,
        "by_agent": list(&by[1], "agent"),
        "by_model": list(&by[2], "model"),
        "by_activity": list(&by_activity, "activity"),
        "unpriced_models": unpriced,
        "limits": current_limits_with_live(
            &manifest.entries,
            &oversized_keys,
            &live_limits,
            time::OffsetDateTime::now_utc().unix_timestamp(),
        ),
        "measured_savings": ledger.map_or_else(
            || measured_savings_in(state, &first),
            measured_savings_from,
        ),
        "read": {"files": files, "new_bytes": new_bytes, "ms": started.elapsed().as_millis()},
    });
    #[cfg(feature = "memory")]
    {
        payload["fix_recall_helpfulness"] = crate::fix_help::report(state, &first);
    }
    Ok((payload, dirty))
}

/// When a shard cannot be persisted (`ShardWrite::Oversized`), keep reading remaining chunks in
/// memory up to `target_len` so bytes beyond `offset + max_delta` are not silently dropped.
fn drain_remaining_delta(
    file: &Path,
    agent: &str,
    parse: Parse,
    st: &mut FileState,
    target_len: u64,
    max_delta: u64,
) -> u64 {
    if file.extension().is_some_and(|x| x == "zstd") {
        return 0;
    }
    let mut extra = 0u64;
    while st.offset < target_len {
        let prev_offset = st.offset;
        match delta::read_file_delta_with_limit(
            file,
            agent,
            parse,
            st,
            max_delta,
            delta::MAX_LINE_BYTES,
        ) {
            Ok((more, _)) => {
                extra = extra.saturating_add(more);
                if more == 0 || st.offset <= prev_offset {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    extra
}

#[cfg(test)]
mod drain_tests {
    use super::*;

    #[test]
    fn drain_remaining_delta_reads_all_chunks_until_eof_or_partial_line() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("oversized.jsonl");
        let lines = [
            "{\"n\":1}\n",
            "{\"n\":2}\n",
            "{\"n\":3}\n",
            "{\"n\":4}\n",
            "{\"partial\"",
        ]
        .concat();
        std::fs::write(&file, &lines).unwrap();
        let len = lines.len() as u64;

        let parse: Parse = |line, _st| {
            let v: Value = serde_json::from_slice(line).ok()?;
            let n = v["n"].as_u64()?;
            Some((
                "2026-12-28".to_string(),
                format!("m{n}"),
                Tokens {
                    requests: 1,
                    ..Tokens::default()
                },
            ))
        };

        let mut st = FileState::default();
        let (first, changed) =
            delta::read_file_delta_with_limit(&file, "codex", parse, &mut st, 10, 64).unwrap();
        assert_eq!(first, 8);
        assert!(changed);
        assert_eq!(st.rows.len(), 1);

        let extra = drain_remaining_delta(&file, "codex", parse, &mut st, len, 10);
        assert_eq!(extra, 24);
        assert_eq!(st.offset, 32);
        assert_eq!(st.rows.len(), 4);
        assert!(st.rows.contains_key("2026-12-28|codex|m4"));
    }
}

/// Like [`current_limits`], but ignores stale manifest entries for keys whose fresh shard was oversized
/// and includes their live in-memory limits instead.
pub(super) fn current_limits_with_live(
    entries: &BTreeMap<String, Entry>,
    oversized_keys: &HashSet<String>,
    live_limits: &[(String, Limit)],
    now: i64,
) -> Value {
    let manifest_iter = entries
        .iter()
        .filter(|(k, _)| !oversized_keys.contains(k.as_str()))
        .flat_map(|(_, e)| e.limits.iter());
    let live_iter = live_limits.iter().map(|(k, l)| (k, l));
    current_limits(manifest_iter.chain(live_iter), now)
}

/// The newest limit per agent and window across all files, for windows that have not reset yet (a past reset means the
/// share used is no longer known). Read from local session files only; no account endpoint is called.
pub(super) fn current_limits<'a>(
    entries: impl IntoIterator<Item = (&'a String, &'a Limit)>,
    now: i64,
) -> Value {
    let mut newest: BTreeMap<&str, Limit> = BTreeMap::new();
    for (k, l) in entries {
        let e = newest.entry(k.as_str()).or_insert(*l);
        if l.seen >= e.seen {
            *e = *l;
        }
    }
    let current: Vec<Value> = newest
        .into_iter()
        .filter(|(_, l)| l.resets_at > now)
        .map(|(k, l)| {
            let (agent, window) = k.split_once('|').unwrap_or((k, ""));
            json!({"agent": agent, "window": window, "used_percent": l.used_percent, "resets_at": l.resets_at,
                   "resets_in_minutes": l.resets_at.saturating_sub(now).saturating_add(59) / 60, "seen_at": l.seen})
        })
        .collect();
    json!({"current": current,
           "note": "from the agents' session files only: Codex writes the share used on every turn; Claude Code writes a limit only when one is hit (100 %), so it shows here only until that limit resets; times in Unix seconds"})
}

#[cfg(test)]
pub(super) fn limits(index: &Index, now: i64) -> Value {
    current_limits(index.files.values().flat_map(|st| &st.limits), now)
}

pub(super) fn measured_savings_in(state: &Path, first: &str) -> Value {
    measured_savings_from(&lean_ledger(state, first))
}

fn measured_savings_from(ledger: &Value) -> Value {
    let not_measured = json!([
        "behaviour skills: a saving exists only against a benchmark without them, so it is an estimate, not shown here"
    ]);
    json!({
        "source": "Footnote Lean (usage/lean.jsonl: shell output filters and trimmed search results)",
        "note": "bytes measured directly before and after filtering; tokens estimated as bytes / 4; not priced, because trimmed output would also have been re-read at cache rates on later turns",
        "shell": ledger["shell"],
        "footnote": ledger["footnote"],
        "total_saved_bytes": ledger["total_saved_bytes"],
        "total_saved_tokens_estimate": ledger["total_saved_tokens_estimate"],
        "not_measured": not_measured,
    })
}

fn cache_hit_share_of(totals: &Value) -> f64 {
    let input = u128::from(totals["input"].as_u64().unwrap_or(0));
    let cache_read = u128::from(totals["cache_read"].as_u64().unwrap_or(0));
    let cache_write = u128::from(totals["cache_write_5m"].as_u64().unwrap_or(0))
        + u128::from(totals["cache_write_1h"].as_u64().unwrap_or(0));
    let prompt_total = input + cache_read + cache_write;
    if prompt_total > 0 {
        ((cache_read as f64 / prompt_total as f64) * 1000.0).round() / 1000.0
    } else {
        0.0
    }
}

/// `footnote gain [--days N] [--attrib] [--missed]`: Footnote Lean savings ledger (shell output filters, handle
/// re-retrieval miss rate, trimmed MCP search results), optional token/cache-bucket attribution, and uncovered
/// shell command discovery (#351, #381).
pub fn gain(days: u16, attrib: bool, missed: bool) -> Result<Value> {
    let state = crate::state::state_dir()?;
    let first = (time::OffsetDateTime::now_utc().date()
        - time::Duration::days(i64::from(days) - 1))
    .to_string();
    let ledger = lean_ledger(&state, &first);
    let mut out = json!({
        "days": days,
        "from": first,
        "source": "Footnote Lean (usage/lean.jsonl)",
        "shell": ledger["shell"],
        "footnote": ledger["footnote"],
        "hook_decisions": hook_decisions(&state, &first),
        "total_saved_bytes": ledger["total_saved_bytes"],
        "total_saved_tokens_estimate": ledger["total_saved_tokens_estimate"],
    });
    if attrib {
        let (u, _) = usage_with_ledger(&state, &sources(), days, Some(&ledger))?;
        let cache_hit_share = cache_hit_share_of(&u["totals"]);
        out["attribution"] = json!({
            "prices": u["prices"],
            "totals": u["totals"],
            "cache_hit_share": cache_hit_share,
            "by_agent": u["by_agent"],
            "by_model": u["by_model"],
            "by_day": u["by_day"],
        });
    }
    if missed {
        out["missed"] = missed_commands(&state, days, &first);
        // No session was found: inside WSL, say when that is because the agent runs on Windows (#353).
        if out["missed"]["files_scanned"] == 0 {
            let warnings = crate::wsl::warnings();
            if !warnings.is_empty() {
                out["missed"]["wsl_note"] = json!(format!(
                    "No agent sessions were found here. {}",
                    warnings.join(" ")
                ));
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod w4b_report_tests {
    use super::*;

    #[test]
    fn warm_multiple_transcripts_keep_shards_and_aggregates() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let sessions = t.path().join("claude");
        std::fs::create_dir_all(&sessions).unwrap();
        let today = time::OffsetDateTime::now_utc().date().to_string();
        for (id, input) in [("one", 120), ("two", 240)] {
            let line = json!({
                "type": "assistant", "timestamp": format!("{today}T12:00:00Z"),
                "message": {"id": id, "model": "claude-sonnet-4-5",
                    "usage": {"input_tokens": input, "output_tokens": 30}}
            });
            std::fs::write(sessions.join(format!("{id}.jsonl")), format!("{line}\n")).unwrap();
        }
        let sources = [("claude-code", sessions, claude_line as Parse)];
        let (first, wrote) = usage_with_sources(&state, &sources, 7).unwrap();
        assert!(wrote);
        assert_eq!(first["totals"]["input"], 360);
        let shards = state.join("usage/files");
        let snapshots: Vec<_> = std::fs::read_dir(shards)
            .unwrap()
            .map(|e| {
                let path = e.unwrap().path();
                let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
                let old =
                    std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
                file.set_times(std::fs::FileTimes::new().set_modified(old))
                    .unwrap();
                (
                    path.clone(),
                    std::fs::read(&path).unwrap(),
                    std::fs::metadata(path).unwrap().modified().unwrap(),
                )
            })
            .collect();
        assert_eq!(snapshots.len(), 2);
        let (warm, wrote) = usage_with_sources(&state, &sources, 7).unwrap();
        assert!(!wrote);
        assert_eq!(warm["totals"], first["totals"]);
        assert_eq!(warm["by_activity"], first["by_activity"]);
        for (path, bytes, modified) in snapshots {
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
            assert_eq!(
                std::fs::metadata(path).unwrap().modified().unwrap(),
                modified
            );
        }
    }

    /// Results come back in input order, whichever thread finished first: callers merge them in that order, so float
    /// totals and sample lists stay the same from one run to the next (#731).
    #[test]
    fn par_map_keeps_the_input_order() {
        let out = par_map((0..64u64).collect(), |i| {
            if i % 3 == 0 {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            i
        });
        assert_eq!(out, (0..64u64).collect::<Vec<_>>());
    }

    #[test]
    fn usage_preserves_existing_shard_on_transient_failed_worker() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let sessions_dir = t.path().join("claude");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&sessions_dir).unwrap();

        let today = time::OffsetDateTime::now_utc().date().to_string();
        let line = json!({
            "type": "assistant",
            "timestamp": format!("{today}T12:00:00Z"),
            "message": {
                "id": "m-fail-1",
                "model": "claude-sonnet-4-5",
                "usage": {"input_tokens": 120, "output_tokens": 30}
            }
        })
        .to_string();
        let zstd_path = sessions_dir.join("sess.jsonl.zstd");
        let compressed = zstd::encode_all(format!("{line}\n").as_bytes(), 0).unwrap();
        std::fs::write(&zstd_path, compressed).unwrap();

        let source_list = [("claude-code", sessions_dir.clone(), claude_line as Parse)];
        let (first_rep, _) = usage_with_sources(&state, &source_list, 7).unwrap();
        assert_eq!(first_rep["totals"]["input"], 120);
        assert_eq!(first_rep["totals"]["output"], 30);

        // Corrupt the .zstd file so read_file_delta returns Err (simulating transient read error).
        std::fs::write(&zstd_path, b"not-valid-zstd").unwrap();
        let (second_rep, _) = usage_with_sources(&state, &source_list, 7).unwrap();
        assert_eq!(
            second_rep["totals"]["input"], 120,
            "existing shard totals must be preserved on transient WorkerOutcome::Failed"
        );
        assert_eq!(second_rep["totals"]["output"], 30);
    }

    #[test]
    fn session_in_and_usage_respect_caller_state_litellm_cache_and_content_hash() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let sessions_dir = t.path().join("claude");
        std::fs::create_dir_all(state.join("usage")).unwrap();
        std::fs::create_dir_all(&sessions_dir).unwrap();

        let today = time::OffsetDateTime::now_utc().date().to_string();
        let sess = sessions_dir.join("s.jsonl");
        let line = json!({
            "type": "assistant",
            "timestamp": format!("{today}T12:00:00Z"),
            "message": {
                "id": "m-price-1",
                "model": "custom-test-model-xyz",
                "usage": {"input_tokens": 1_000_000, "output_tokens": 0}
            }
        })
        .to_string();
        std::fs::write(&sess, format!("{line}\n")).unwrap();

        let cache1 = json!({
            "synced_at": today,
            "models": {
                "custom-test-model-xyz": {"input": 10.0, "write_5m": 10.0, "write_1h": 10.0, "read": 1.0, "output": 20.0}
            }
        });
        std::fs::write(
            state.join("usage/litellm_prices.json"),
            serde_json::to_vec(&cache1).unwrap(),
        )
        .unwrap();

        let sess_out = session_in(Some(&state), &sess).unwrap();
        assert!((sess_out["totals"]["api_price_usd"].as_f64().unwrap() - 10.0).abs() < 1e-6);

        let source_list = [("claude-code", sessions_dir, claude_line as Parse)];
        let (rep1, _) = usage_with_sources(&state, &source_list, 7).unwrap();
        assert!((rep1["totals"]["api_price_usd"].as_f64().unwrap() - 10.0).abs() < 1e-6);

        // Same-day price update must invalidate cached shard via content hash.
        let cache2 = json!({
            "synced_at": today,
            "models": {
                "custom-test-model-xyz": {"input": 25.0, "write_5m": 25.0, "write_1h": 25.0, "read": 2.5, "output": 50.0}
            }
        });
        std::fs::write(
            state.join("usage/litellm_prices.json"),
            serde_json::to_vec(&cache2).unwrap(),
        )
        .unwrap();
        let (rep2, _) = usage_with_sources(&state, &source_list, 7).unwrap();
        assert!(
            (rep2["totals"]["api_price_usd"].as_f64().unwrap() - 25.0).abs() < 1e-6,
            "same-day litellm price update must recompute shard costs"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_usage_index_is_ignored_and_rebuilt() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let sessions_dir = t.path().join("claude");
        let usage_dir = state.join("usage");
        std::fs::create_dir_all(&usage_dir).unwrap();
        std::fs::create_dir_all(&sessions_dir).unwrap();

        let index_path = usage_dir.join("index.json");
        let f = std::fs::File::create(&index_path).unwrap();
        f.set_len(INDEX_MAX_BYTES + 1).unwrap();
        drop(f);
        assert!(read_usage_index_bytes(&index_path, INDEX_MAX_BYTES).is_none());
        assert!(read_usage_index_bytes(&index_path, 16).is_none());

        let today = time::OffsetDateTime::now_utc().date().to_string();
        let line = json!({
            "type": "assistant",
            "timestamp": format!("{today}T12:00:00Z"),
            "message": {
                "id": "m-cap-1",
                "model": "claude-sonnet-4-5",
                "usage": {"input_tokens": 111, "output_tokens": 22}
            }
        })
        .to_string();
        std::fs::write(sessions_dir.join("sess.jsonl"), format!("{line}\n")).unwrap();

        let source_list = [("claude-code", sessions_dir, claude_line as Parse)];
        let (rep, wrote) = usage_with_sources(&state, &source_list, 7).unwrap();
        assert!(wrote);
        assert_eq!(rep["totals"]["input"], 111);
        assert_eq!(rep["totals"]["output"], 22);

        let rebuilt_len = std::fs::metadata(&index_path).unwrap().len();
        assert!(rebuilt_len < INDEX_MAX_BYTES);
        assert!(read_usage_index_bytes(&index_path, INDEX_MAX_BYTES).is_some());
    }

    #[test]
    fn extreme_overhead_and_limit_arithmetic_saturates() {
        assert_eq!(
            fixed_overhead_from_first(u64::MAX, u64::MAX, u64::MAX),
            (Some(u64::MAX), Some(1.0))
        );
        assert_eq!(
            fixed_overhead_from_first(u64::MAX, 1, 100),
            (Some(u64::MAX), Some(0.0))
        );

        let key = "codex|5h".to_string();
        let lim = Limit {
            seen: 1,
            used_percent: 50.0,
            resets_at: i64::MAX,
        };
        let out = current_limits([(&key, &lim)], -100);
        assert_eq!(out["current"][0]["resets_in_minutes"], i64::MAX / 60);
    }

    #[test]
    fn cache_hit_share_handles_multiple_u64_max_buckets() {
        let all_max = json!({
            "input": u64::MAX,
            "cache_read": u64::MAX,
            "cache_write_5m": u64::MAX,
            "cache_write_1h": u64::MAX,
        });
        assert_eq!(cache_hit_share_of(&all_max), 0.25);

        let writes_max = json!({
            "input": 0,
            "cache_read": 0,
            "cache_write_5m": u64::MAX,
            "cache_write_1h": u64::MAX,
        });
        assert_eq!(cache_hit_share_of(&writes_max), 0.0);

        let zero = json!({
            "input": 0,
            "cache_read": 0,
            "cache_write_5m": 0,
            "cache_write_1h": 0,
        });
        assert_eq!(cache_hit_share_of(&zero), 0.0);
    }

    #[test]
    fn current_limits_with_live_covers_new_and_stale_oversized_shards() {
        let now = 1_000;
        let mut stale_state = FileState::default();
        stale_state.limits.insert(
            "codex|5h".to_string(),
            Limit {
                seen: 100,
                used_percent: 25.0,
                resets_at: now + 3_600,
            },
        );
        stale_state.limits.insert(
            "codex|7d".to_string(),
            Limit {
                seen: 200,
                used_percent: 80.0,
                resets_at: now + 7_200,
            },
        );
        let mut normal_state = FileState::default();
        normal_state.limits.insert(
            "claude-code|5h".to_string(),
            Limit {
                seen: 150,
                used_percent: 100.0,
                resets_at: now + 1_800,
            },
        );

        let mut entries = BTreeMap::new();
        entries.insert("stale-oversized".to_string(), Entry::of(&stale_state));
        entries.insert("normal".to_string(), Entry::of(&normal_state));

        let mut oversized_keys = HashSet::new();
        oversized_keys.insert("stale-oversized".to_string());
        oversized_keys.insert("new-oversized".to_string());

        let live_limits = vec![
            (
                "codex|5h".to_string(),
                Limit {
                    seen: 50, // lower than stale manifest entry; stale entry must be excluded
                    used_percent: 90.0,
                    resets_at: now + 3_600,
                },
            ),
            (
                "codex|new".to_string(),
                Limit {
                    seen: 300,
                    used_percent: 42.0,
                    resets_at: now + 5_400,
                },
            ),
        ];

        let out = current_limits_with_live(&entries, &oversized_keys, &live_limits, now);
        let current = out["current"].as_array().unwrap();
        let by_key: BTreeMap<String, f64> = current
            .iter()
            .map(|item| {
                (
                    format!(
                        "{}|{}",
                        item["agent"].as_str().unwrap(),
                        item["window"].as_str().unwrap()
                    ),
                    item["used_percent"].as_f64().unwrap(),
                )
            })
            .collect();
        assert_eq!(by_key.len(), 3);
        assert_eq!(by_key["claude-code|5h"], 100.0);
        assert_eq!(by_key["codex|5h"], 90.0);
        assert_eq!(by_key["codex|new"], 42.0);
        assert!(!by_key.contains_key("codex|7d"));
    }
}
