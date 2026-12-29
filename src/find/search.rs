#[cfg(feature = "library")]
use super::corpora::{corpora, record_searched};
#[cfg(feature = "library")]
use super::presence::Presence;
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::path::Path;
#[cfg(any(feature = "memory", feature = "library", feature = "code"))]
use std::path::PathBuf;

#[cfg(any(feature = "memory", feature = "library", feature = "code"))]
pub(super) fn on(state: &Path, product: &str) -> bool {
    footnote_core::config::policy_bool_switch(state, &format!("{product}.enabled"), true)
}

#[cfg(any(feature = "memory", feature = "library", feature = "code"))]
pub(super) fn text(v: &Value, max: usize) -> String {
    v.as_str().unwrap_or_default().chars().take(max).collect()
}

pub(super) fn find_rpc_params(query: &str, limit: usize, allow_live_fetch: bool) -> Value {
    json!({"query": query, "limit": limit, "allow_live_fetch": allow_live_fetch})
}

pub(super) fn try_daemon_find(query: &str, limit: usize, allow_live_fetch: bool) -> Option<Value> {
    if std::env::var_os("FOOTNOTE_NO_LIVE_FETCH").is_some() {
        return None;
    }
    let state = crate::state::state_dir().ok()?;
    #[cfg(feature = "memory")]
    let db = crate::status::memory_db(&state).ok()?;
    #[cfg(not(feature = "memory"))]
    let db = state.join("memory.db");
    crate::daemon::call(
        &db,
        "footnote_find",
        &find_rpc_params(query, limit, allow_live_fetch),
    )
    .ok()
}

pub fn find(query: &str, limit: usize, allow_live_fetch: bool) -> Result<Value> {
    let trimmed = query.trim();
    ensure!(
        !trimmed.is_empty() && trimmed.chars().count() <= 500,
        "the query must hold 1 to 500 characters"
    );
    if let Some(v) = try_daemon_find(trimmed, limit, allow_live_fetch) {
        return Ok(v);
    }
    find_local(trimmed, limit, allow_live_fetch)
}

/// Opt-in per-stage timing for `footnote find`, gated by `FOOTNOTE_FIND_TIMING=1` (#384).
/// Zero overhead when unset: `Instant::now()` is never called unless enabled.
pub(super) struct FindTiming {
    enabled: bool,
    presence_scan_us: std::sync::atomic::AtomicU64,
    model_resolve_us: std::sync::atomic::AtomicU64,
    memory_search_us: std::sync::atomic::AtomicU64,
    library_open_and_models_us: std::sync::atomic::AtomicU64,
    library_search_us: std::sync::atomic::AtomicU64,
    code_search_us: std::sync::atomic::AtomicU64,
    record_searched_us: std::sync::atomic::AtomicU64,
    merge_and_render_us: std::sync::atomic::AtomicU64,
}

impl FindTiming {
    pub(super) fn from_env() -> Self {
        let enabled = std::env::var_os("FOOTNOTE_FIND_TIMING").is_some_and(|v| v == "1");
        Self {
            enabled,
            presence_scan_us: std::sync::atomic::AtomicU64::new(0),
            model_resolve_us: std::sync::atomic::AtomicU64::new(0),
            memory_search_us: std::sync::atomic::AtomicU64::new(0),
            library_open_and_models_us: std::sync::atomic::AtomicU64::new(0),
            library_search_us: std::sync::atomic::AtomicU64::new(0),
            code_search_us: std::sync::atomic::AtomicU64::new(0),
            record_searched_us: std::sync::atomic::AtomicU64::new(0),
            merge_and_render_us: std::sync::atomic::AtomicU64::new(0),
        }
    }

    fn start(&self) -> Option<std::time::Instant> {
        self.enabled.then(std::time::Instant::now)
    }

    #[cfg(any(feature = "memory", feature = "library", feature = "code"))]
    fn add(slot: &std::sync::atomic::AtomicU64, started: Option<std::time::Instant>) {
        if let Some(t) = started {
            slot.fetch_add(
                t.elapsed().as_micros() as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
    }

    fn emit(&self, total: Option<std::time::Instant>) {
        let Some(total) = total else {
            return;
        };
        let ms = |slot: &std::sync::atomic::AtomicU64| {
            (slot.load(std::sync::atomic::Ordering::Relaxed) as f64) / 1000.0
        };
        let payload = json!({
            "event": "find_timing",
            "total_ms": (total.elapsed().as_micros() as f64) / 1000.0,
            "stages": {
                "presence_scan": ms(&self.presence_scan_us),
                "model_resolve": ms(&self.model_resolve_us),
                "memory_search": ms(&self.memory_search_us),
                "library_open_and_models": ms(&self.library_open_and_models_us),
                "library_search": ms(&self.library_search_us),
                "code_search": ms(&self.code_search_us),
                "record_searched": ms(&self.record_searched_us),
                "merge_and_render": ms(&self.merge_and_render_us),
            }
        });
        eprintln!("{payload}");
    }
}

pub(crate) fn find_local(query: &str, limit: usize, allow_live_fetch: bool) -> Result<Value> {
    let query = query.trim();
    ensure!(
        !query.is_empty() && query.chars().count() <= 500,
        "the query must hold 1 to 500 characters"
    );
    let timing = FindTiming::from_env();
    let total_start = timing.start();
    let state = crate::state::state_dir()?;
    #[cfg(any(feature = "memory", feature = "library"))]
    let models = {
        let t_mod = timing.start();
        let m = resolve_search_models(&state);
        FindTiming::add(&timing.model_resolve_us, t_mod);
        m
    };
    let (mem, lib, cd) = std::thread::scope(|s| {
        let state_ref = &state;
        let timing_ref = &timing;
        #[cfg(any(feature = "memory", feature = "library"))]
        let models_ref = &models;
        #[cfg(feature = "memory")]
        let h_mem = s.spawn(move || memory(state_ref, query, limit, models_ref, timing_ref));
        #[cfg(not(feature = "memory"))]
        let h_mem = s.spawn(move || memory(state_ref, query, limit, timing_ref));
        #[cfg(feature = "library")]
        let h_lib = s.spawn(move || {
            library(
                state_ref,
                query,
                limit,
                models_ref,
                timing_ref,
                allow_live_fetch,
            )
        });
        #[cfg(not(feature = "library"))]
        let h_lib = s.spawn(move || library(state_ref, query, limit, timing_ref, allow_live_fetch));
        let cd = code(state_ref, query, limit, timing_ref);
        let mem = h_mem
            .join()
            .unwrap_or_else(|_| answer("memory", || anyhow::bail!("memory search panicked")));
        let lib = h_lib
            .join()
            .unwrap_or_else(|_| answer("library", || anyhow::bail!("library search panicked")));
        (mem, lib, cd)
    });
    let out = json!({"query": query, "products": [mem, lib, cd]});
    timing.emit(total_start);
    Ok(out)
}

/// Library-only variant of [`find_local`] for `joined_recall_response`, which replaces Memory and
/// Code with its own joined products and only needs to know whether those two are `off`/`not_built`.
pub(crate) fn find_local_library(query: &str, limit: usize) -> Result<Value> {
    let query = query.trim();
    ensure!(
        !query.is_empty() && query.chars().count() <= 500,
        "the query must hold 1 to 500 characters"
    );
    let timing = FindTiming::from_env();
    let total_start = timing.start();
    let state = crate::state::state_dir()?;
    #[cfg(feature = "library")]
    let models = {
        let t_mod = timing.start();
        let m = resolve_search_models(&state);
        FindTiming::add(&timing.model_resolve_us, t_mod);
        m
    };
    #[cfg(feature = "memory")]
    let mem = off(&state, "memory")
        .unwrap_or_else(|| json!({"product": "memory", "state": "ok", "results": []}));
    #[cfg(not(feature = "memory"))]
    let mem = not_built("memory");
    #[cfg(feature = "library")]
    let lib = library(&state, query, limit, &models, &timing, false);
    #[cfg(not(feature = "library"))]
    let lib = library(&state, query, limit, &timing, false);
    #[cfg(feature = "code")]
    let cd = off(&state, "code")
        .unwrap_or_else(|| json!({"product": "code", "state": "ok", "results": []}));
    #[cfg(not(feature = "code"))]
    let cd = not_built("code");
    let out = json!({"query": query, "products": [mem, lib, cd]});
    timing.emit(total_start);
    Ok(out)
}

/// What Memory and Library hold about a code symbol, added to `footnote code` answers (CODE-GRAPH-DESIGN.md section 12): past
/// fixes and decisions that name it, and documentation passages about it. Keyword search only: a symbol name is an exact word,
/// and a lookup must stay fast (no model load). A corpus whose derived lexical index is missing, behind or being built is
/// searched with FTS5: a code answer never builds an index nor waits for another process's build (#421).
#[cfg(feature = "code")]
pub fn related(name: &str, files: &[String], limit: usize, project: Option<&str>) -> Value {
    footnote_search::lexical::ready_only(|| related_now(name, files, limit, true, project))
}

/// Only the `memory` half of [`related`]: no Library corpus is opened or searched.
#[cfg(feature = "code")]
pub fn related_memories(
    name: &str,
    files: &[String],
    limit: usize,
    project: Option<&str>,
) -> Value {
    let mut v =
        footnote_search::lexical::ready_only(|| related_now(name, files, limit, false, project));
    v.get_mut("memory").map_or(Value::Null, Value::take)
}

#[cfg(feature = "code")]
pub(super) fn related_now(
    name: &str,
    files: &[String],
    limit: usize,
    with_library: bool,
    project: Option<&str>,
) -> Value {
    if limit == 0 {
        return json!({"memory": [], "library": []});
    }
    let Ok(state) = crate::state::state_dir() else {
        return json!(null);
    };
    let _ = (name, files, limit, with_library, project, &state); // used only when Memory or Library is in the build
    #[cfg(any(feature = "memory", feature = "library"))]
    let words_in = |c: &rusqlite::Connection, is_memory: bool| -> Result<Vec<Value>> {
        // The word search splits `search_db` into "search" and "db"; keep only passages that name the symbol itself.
        let hits = crate::app::search(
            c,
            name,
            limit.saturating_mul(10).clamp(1, 20),
            &search_filters(c, is_memory, Some(project.unwrap_or_default()))?,
        )?;
        Ok(hits["results"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|h| {
                names(
                    h["text"].as_str().or(h["snippet"].as_str()).unwrap_or(""),
                    name,
                )
            })
            .take(limit)
            .cloned()
            .collect())
    };
    #[cfg(feature = "library")]
    let words =
        |db: &Path| -> Result<Vec<Value>> { words_in(&crate::app::open(db, false)?, false) };
    #[cfg(feature = "memory")]
    let memory = if on(&state, "memory") {
        let db = crate::status::memory_db(&state)
            .ok()
            .filter(|db| db.exists());
        // Memories anchored to the symbol or its files first (exact), then passages that name it as code.
        let mut anchors: Vec<String> = std::iter::once(name)
            .chain(files.iter().map(String::as_str))
            .filter_map(footnote_memory::anchor)
            .collect();
        anchors.dedup();
        // One connection for both searches, and no word search once the anchored memories fill `limit`.
        let c = db
            .as_deref()
            .and_then(|db| crate::app::open(db, false).ok());
        let mut hits: Vec<Value> = c
            .as_ref()
            .and_then(|c| {
                footnote_memory::anchored_in_scope(
                    c,
                    &anchors,
                    Some(project.unwrap_or_default()),
                    limit,
                )
                .ok()
            })
            .unwrap_or_default()
            .into_iter()
            .map(|h| {
                let mut item =
                    json!({"id": h["id"], "text": text(&h["text"], 300), "match": "anchor"});
                footnote_memory::carry_external_origin(&h, &mut item);
                item
            })
            .collect();
        if hits.len() < limit {
            let mut found = c
                .as_ref()
                .and_then(|c| words_in(c, true).ok())
                .unwrap_or_default();
            if let Some(c) = c.as_ref() {
                footnote_memory::label_external(c, &mut found);
            }
            for h in found {
                if hits.len() < limit && !hits.iter().any(|x| x["id"] == h["id"]) {
                    let mut item =
                        json!({"id": h["id"], "text": text(&h["text"], 300), "match": "text"});
                    footnote_memory::carry_external_origin(&h, &mut item);
                    hits.push(item);
                }
            }
        }
        hits
    } else {
        Vec::new()
    };
    #[cfg(not(feature = "memory"))]
    let memory: Vec<Value> = Vec::new();
    #[cfg(feature = "library")]
    let (library, skipped): (Vec<Value>, usize) = if with_library && on(&state, "library") {
        let mut probe = Presence::default();
        let list: Vec<PathBuf> = corpora(&state)
            .into_iter()
            .filter(|db| probe.of(db) == Some(true))
            .collect();
        let deadline = std::time::Instant::now() + RELATED_DEADLINE;
        let (hits, skipped) = related_library(&list, limit, deadline, words);
        let hits = hits
            .into_iter()
            .map(|h| json!({"path": h["path"], "line": h["line"], "heading": h["heading"],
                            "text": text(if h["text"].is_string() { &h["text"] } else { &h["snippet"] }, 300)}))
            .collect();
        (hits, skipped)
    } else {
        (Vec::new(), 0)
    };
    #[cfg(not(feature = "library"))]
    let (library, skipped): (Vec<Value>, usize) = (Vec::new(), 0);
    let mut out = json!({"memory": memory, "library": library});
    if skipped > 0 {
        out["skipped"] = json!(skipped);
    }
    out
}

/// Adds `memories: {count, recent}` to each block of an architecture map: memories anchored to files under that block
/// (the map's memory pills), limited to global memories plus those of the project at `root` (#473). Without Memory in the
/// build, switched off, unreadable or without a project, blocks are left as they are.
#[cfg(feature = "code")]
pub fn add_block_memories(map: &mut Value, root: &Path) {
    #[cfg(feature = "memory")]
    {
        let Ok(state) = crate::state::state_dir() else {
            return;
        };
        if !on(&state, "memory") {
            return;
        }
        let project =
            footnote_memory::normalize_scope(&crate::hook::project_of(&root.to_string_lossy()));
        if project.is_empty() || project == "personal" {
            return;
        }
        let Some(c) = crate::status::memory_db(&state)
            .ok()
            .filter(|db| db.exists())
            .and_then(|db| crate::app::open(&db, false).ok())
        else {
            return;
        };
        for b in map["blocks"].as_array_mut().into_iter().flatten() {
            let name = b["name"].as_str().unwrap_or("").to_string();
            if let Ok((count, recent)) =
                footnote_memory::anchored_under(&c, &name, Some(&project), 3)
            {
                let recent: Vec<Value> = recent
                    .into_iter()
                    .map(|m| {
                        let mut item = json!({"id": m["id"], "kind": m["kind"], "observed_at": m["observed_at"], "text": text(&m["text"], 300)});
                        footnote_memory::carry_external_origin(&m, &mut item);
                        item
                    })
                    .collect();
                b["memories"] = json!({"count": count, "recent": recent});
            }
        }
    }
    #[cfg(not(feature = "memory"))]
    let _ = (map, root);
}

/// Whether `text` names the symbol: written as code (`` `name` `` or `name(`), or as a whole word when the name cannot be an
/// ordinary word (an underscore, an inner capital or a digit), so `usage` does not match prose about usage.
#[cfg(all(feature = "code", any(feature = "memory", feature = "library")))]
pub(super) fn names(text: &str, name: &str) -> bool {
    if text.contains(&format!("`{name}`")) || text.contains(&format!("{name}(")) {
        return true;
    }
    let identifier = name.contains('_')
        || name.chars().skip(1).any(char::is_uppercase)
        || name.chars().any(|c| c.is_ascii_digit());
    let word = |c: char| c.is_alphanumeric() || c == '_';
    identifier
        && text.match_indices(name).any(|(i, _)| {
            !text[..i].chars().next_back().is_some_and(word)
                && !text[i + name.len()..].chars().next().is_some_and(word)
        })
}

/// One product's answer: its results, or why there are none (off, not in this build, nothing to search, an error).
pub(super) fn answer(product: &str, run: impl FnOnce() -> Result<Value>) -> Value {
    match run() {
        Ok(v) => {
            let mut v = v;
            v["product"] = json!(product);
            v
        }
        Err(e) => {
            json!({"product": product, "state": "error", "error": format!("{e:#}"), "results": []})
        }
    }
}

#[cfg_attr(
    all(feature = "memory", feature = "library", feature = "code"),
    allow(dead_code)
)]
pub(super) fn not_built(product: &str) -> Value {
    json!({"product": product, "state": "not_built", "results": []})
}

/// Pre-resolved configured and installed models for a single `find` request (#217, #384).
/// Resolving both sets once avoids scanning `<state>/models`, reading `manifest.json`, and
/// hashing model files on every corpus when a corpus has no vectors from the configured models.
#[cfg(any(feature = "memory", feature = "library"))]
pub(super) struct SearchModels {
    pub(super) configured_dirs: Vec<PathBuf>,
    pub(super) configured: std::sync::OnceLock<Vec<crate::semantic::ResolvedModel>>,
    pub(super) installed_dirs: Vec<PathBuf>,
    pub(super) installed: std::sync::OnceLock<Vec<crate::semantic::ResolvedModel>>,
}

#[cfg(any(feature = "memory", feature = "library"))]
impl SearchModels {
    fn configured(&self) -> &[crate::semantic::ResolvedModel] {
        self.configured.get_or_init(|| {
            self.configured_dirs
                .iter()
                .filter_map(|p| crate::semantic::resolve(p).ok())
                .collect()
        })
    }

    fn installed(&self) -> &[crate::semantic::ResolvedModel] {
        self.installed.get_or_init(|| {
            self.installed_dirs
                .iter()
                .filter_map(|p| {
                    // Reuse already-resolved configured model when paths match to avoid re-reading manifest.json.
                    if let Some(existing) = self.configured().iter().find(|(cp, _, _)| cp == p) {
                        Some(existing.clone())
                    } else {
                        crate::semantic::resolve(p).ok()
                    }
                })
                .collect()
        })
    }
}

/// Fast-path check: does this database have at least one stored embedding vector?
/// Unembedded corpora return `false` in one indexed lookup, skipping all model matching.
#[cfg(any(feature = "memory", feature = "library"))]
pub(super) fn has_any_embeddings(c: &rusqlite::Connection) -> bool {
    c.query_row("SELECT EXISTS(SELECT 1 FROM embeddings LIMIT 1)", [], |r| {
        r.get::<_, bool>(0)
    })
    .unwrap_or(false)
}

/// Models a corpus is searched with: the ones Memory is configured with that the corpus holds vectors from, as the memory
/// database does, and only when it has none of those (and is not the memory DB), every installed model it has vectors from.
/// Loading each historical model of each corpus put several 200 MB encoders in the resident process at once (#670).
#[cfg(any(feature = "memory", feature = "library"))]
pub(super) fn models_for(
    c: &rusqlite::Connection,
    models: &SearchModels,
    is_memory: bool,
) -> Vec<crate::semantic::ResolvedModel> {
    if !has_any_embeddings(c) {
        return Vec::new();
    }
    let preferred = crate::semantic::embedded_among(c, models.configured());
    if !preferred.is_empty() || is_memory {
        return preferred;
    }
    crate::semantic::embedded_among(c, models.installed())
}

/// Resolve Memory's configured models and list installed model directories once per `find` request (#217, #384),
/// deferring manifest hashing of non-configured installed models until a corpus actually falls back to them.
#[cfg(any(feature = "memory", feature = "library"))]
pub(super) fn resolve_search_models(state: &Path) -> SearchModels {
    let configured_dirs: Vec<PathBuf> = crate::models::in_use(state)
        .unwrap_or_default()
        .into_iter()
        .map(PathBuf::from)
        .filter(|p| crate::models::is_embedding_model_dir(p))
        .collect();
    let mut installed_dirs: Vec<PathBuf> = std::fs::read_dir(crate::models::models_dir(state))
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| crate::models::is_embedding_model_dir(p))
        .collect();
    installed_dirs.sort();
    SearchModels {
        configured_dirs,
        configured: std::sync::OnceLock::new(),
        installed_dirs,
        installed: std::sync::OnceLock::new(),
    }
}

#[cfg(all(test, feature = "memory"))]
#[test]
fn isolation_find_skips_handoffs() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("memory.db");
    let mut c = crate::app::open(&db, true)?;
    footnote_memory::remember(
        &mut c,
        &json!([{
            "kind":"session","scope":"alpha","tags":["handoff"],
            "text":"audit coordinator","observed_at":"2026-12-20"
        }]),
        &[],
        "cli",
    )?;
    let models = resolve_search_models(dir.path());
    assert!(search_db(&db, "coordinator", 4, &models, true, None)?.is_empty());
    Ok(())
}

#[cfg(any(feature = "memory", feature = "library"))]
fn search_filters(
    c: &rusqlite::Connection,
    is_memory: bool,
    project: Option<&str>,
) -> Result<crate::records::Filters> {
    #[cfg(feature = "memory")]
    if is_memory {
        return Ok(crate::records::Filters {
            only: Some(footnote_memory::candidates(c, project, &[])?),
            ..Default::default()
        });
    }
    #[cfg(not(feature = "memory"))]
    let _ = (c, is_memory, project);
    Ok(crate::records::Filters::default())
}

/// Search one Footnote database by words and, when the database has vectors from installed models, by meaning too (what
/// `footnote search` does by default).
#[cfg(any(feature = "memory", feature = "library"))]
pub(super) fn search_db(
    db: &Path,
    query: &str,
    limit: usize,
    models: &SearchModels,
    is_memory: bool,
    timing: Option<&FindTiming>,
) -> Result<Vec<Value>> {
    let t_open = timing.and_then(FindTiming::start);
    let c = crate::app::reader_pool::open(db)?;
    let filters = search_filters(&c, is_memory, None)?;
    let active = models_for(&c, models, is_memory);
    if let Some(t) = timing {
        FindTiming::add(&t.library_open_and_models_us, t_open);
    }
    let t_search = timing.and_then(FindTiming::start);
    let hits = if active.is_empty() {
        crate::app::search(&c, query, limit, &filters)?
    } else {
        crate::semantic::search_resolved(&c, query, limit, &filters, &active)?
    };
    if let Some(t) = timing {
        FindTiming::add(&t.library_search_us, t_search);
    }
    Ok(hits["results"].as_array().cloned().unwrap_or_default())
}

#[cfg(any(feature = "memory", feature = "library", feature = "code"))]
pub(super) fn off(state: &Path, product: &str) -> Option<Value> {
    (!on(state, product)).then(|| json!({"product": product, "state": "off", "results": []}))
}

#[cfg(feature = "memory")]
pub(super) fn memory(
    state: &Path,
    query: &str,
    limit: usize,
    models: &SearchModels,
    timing: &FindTiming,
) -> Value {
    if let Some(v) = off(state, "memory") {
        return v;
    }
    answer("memory", || {
        let t_mem = timing.start();
        let db = crate::status::memory_db(state)?;
        if !db.exists() {
            FindTiming::add(&timing.memory_search_us, t_mem);
            return Ok(json!({"state": "empty", "results": []}));
        }
        // The whole memory database, every project's scope, as the MCP recall tool searches it: someone searching from the
        // launcher wants all their memories, not only the global ones the hook adds to a project's prompt.
        let mut found = search_db(&db, query, limit, models, true, None)?;
        footnote_memory::label_external(&*crate::app::reader_pool::open(&db)?, &mut found);
        let results: Vec<Value> = found
            .into_iter()
            .map(|h| {
                let mut detail = text(&h["heading"], 120);
                if let Some(origin) = footnote_memory::external_origin(&h["origin"]) {
                    detail = format!("{detail} · {origin}");
                }
                json!({"id": h["id"], "title": text(&h["text"], 300), "detail": detail})
            })
            .collect();
        FindTiming::add(&timing.memory_search_us, t_mem);
        Ok(
            json!({"state": if results.is_empty() { "nothing_found" } else { "ok" }, "results": results}),
        )
    })
}

#[cfg(not(feature = "memory"))]
pub(super) fn memory(_: &Path, _: &str, _: usize, _: &FindTiming) -> Value {
    not_built("memory")
}

/// With more corpora than this a live fetch needs the query to name the corpus and the library to have come up short.
#[cfg(feature = "library")]
pub(super) const RESCUE_ALL: usize = 2;
/// Most corpora a live fetch visits for one query.
#[cfg(feature = "library")]
pub(super) const MAX_RESCUED: usize = 2;

/// Whether a weak answer may go and fetch pages live: always for a library of one or two corpora (as before), and for more only
/// when the whole library found fewer hits than were asked for.
#[cfg(feature = "library")]
pub(super) fn may_rescue(corpora: usize, hits: usize, limit: usize) -> bool {
    corpora <= RESCUE_ALL || hits < limit
}

/// One corpus's hit on its way to the library's single ranking.
#[cfg(feature = "library")]
pub(super) struct Ranked {
    /// The hit's fusion score when its corpus was searched by meaning.
    pub(super) score: Option<f64>,
    /// Its place in its corpus's own ranking.
    pub(super) pos: usize,
    pub(super) corpus: usize,
    pub(super) hit: Value,
}

/// The `limit` best hits of every corpus together, best first. Hybrid hits compare by fusion score; when any hit of the lot
/// has none (a corpus searched by words only) every hit is placed by reciprocal rank in its own corpus instead, since the two
/// scales differ. A tie goes to the earlier corpus and rank.
#[cfg(feature = "library")]
pub(super) fn best_ranked(mut hits: Vec<Ranked>, limit: usize) -> Vec<Ranked> {
    let by_score = hits.iter().all(|h| h.score.is_some());
    let key = |h: &Ranked| {
        if by_score {
            h.score.unwrap_or(f64::MIN)
        } else {
            1.0 / (60.0 + h.pos as f64 + 1.0)
        }
    };
    hits.sort_by(|a, b| {
        key(b)
            .total_cmp(&key(a))
            .then(a.corpus.cmp(&b.corpus))
            .then(a.pos.cmp(&b.pos))
    });
    hits.truncate(limit);
    hits
}

/// Longest a code answer's Library passages may keep starting corpus searches (#1084).
#[cfg(all(feature = "code", feature = "library"))]
const RELATED_DEADLINE: std::time::Duration = std::time::Duration::from_secs(2);
/// Longest `find` and `recall` with `all` may keep starting corpus searches (#1084).
#[cfg(feature = "library")]
const LIBRARY_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);

/// Threads that search `corpora` corpora side by side.
#[cfg(feature = "library")]
fn search_workers(corpora: usize) -> usize {
    std::thread::available_parallelism()
        .map_or(4, |n| n.get().clamp(2, 16))
        .min(corpora)
}

/// Searches `dbs` on up to `workers` threads and returns the answers in corpus order, with how many corpora the deadline
/// left out. No corpus is started past `deadline`, nor once the answers hold `enough` hits (`count` of each). The searched
/// corpora are always the first ones of the list, so stopping on `enough` cannot change which hits come first. A search
/// already running is not interrupted. A sweep of more corpora than the index cache holds does not fill it.
#[cfg(feature = "library")]
pub(super) fn fan_out<T: Send>(
    dbs: &[PathBuf],
    workers: usize,
    deadline: std::time::Instant,
    enough: usize,
    search: impl Fn(&Path) -> T + Sync,
    count: impl Fn(&T) -> usize + Sync,
) -> (Vec<T>, usize) {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let bulk = dbs.len() >= footnote_search::lexical::MAX_OPEN;
    let (next, hits) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let expired = AtomicBool::new(false);
    let work = || {
        let mut done = Vec::new();
        // Check before claiming: a claimed corpus is always searched.
        while hits.load(Ordering::Relaxed) < enough {
            if std::time::Instant::now() >= deadline {
                expired.store(true, Ordering::Relaxed);
                break;
            }
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(db) = dbs.get(i) else { break };
            let found = if bulk {
                footnote_search::lexical::bulk_scan(|| search(db))
            } else {
                search(db)
            };
            hits.fetch_add(count(&found), Ordering::Relaxed);
            done.push((i, found));
        }
        done
    };
    let mut done = if workers <= 1 {
        work()
    } else {
        std::thread::scope(|s| {
            let handles: Vec<_> = (0..workers).map(|_| s.spawn(work)).collect();
            handles
                .into_iter()
                .flat_map(|h| h.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
                .collect::<Vec<_>>()
        })
    };
    done.sort_by_key(|(i, _)| *i);
    let skipped = if expired.into_inner() {
        dbs.len() - done.len()
    } else {
        0
    };
    (done.into_iter().map(|(_, found)| found).collect(), skipped)
}

/// The first `limit` passages `words` finds across `dbs`, in corpus order, and the corpora the deadline left out.
#[cfg(all(feature = "code", feature = "library"))]
fn related_library(
    dbs: &[PathBuf],
    limit: usize,
    deadline: std::time::Instant,
    words: impl Fn(&Path) -> Result<Vec<Value>> + Sync,
) -> (Vec<Value>, usize) {
    let (found, skipped) = fan_out(
        dbs,
        search_workers(dbs.len()),
        deadline,
        limit,
        // The flag is per thread: set it in each worker, or one builds a missing index inline (#421).
        |db| footnote_search::lexical::ready_only(|| words(db).unwrap_or_default()),
        Vec::len,
    );
    (found.into_iter().flatten().take(limit).collect(), skipped)
}

#[cfg(all(test, feature = "code", feature = "library"))]
mod fan_out_tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn dbs(n: usize) -> Vec<PathBuf> {
        (0..n).map(|i| PathBuf::from(format!("c{i:02}"))).collect()
    }

    fn name(db: &Path) -> Value {
        json!(db.to_string_lossy())
    }

    #[test]
    fn related_library_answers_in_corpus_order_from_several_threads() {
        let dbs = dbs(40);
        let threads = std::sync::Mutex::new(std::collections::HashSet::new());
        let (hits, skipped) = related_library(
            &dbs,
            dbs.len(),
            Instant::now() + Duration::from_secs(60),
            |db| {
                threads.lock().unwrap().insert(std::thread::current().id());
                // Earlier corpora answer later, so completion order differs from corpus order.
                let i = dbs.iter().position(|d| d == db).unwrap();
                std::thread::sleep(Duration::from_millis((40 - i) as u64 / 4));
                Ok(vec![name(db)])
            },
        );
        assert_eq!(hits, dbs.iter().map(|d| name(d)).collect::<Vec<_>>());
        assert_eq!(skipped, 0);
        assert!(threads.lock().unwrap().len() > 1, "searched in parallel");
    }

    #[test]
    fn related_library_stops_at_enough_hits_without_calling_them_skipped() {
        let dbs = dbs(400);
        let searched = std::sync::atomic::AtomicUsize::new(0);
        let (hits, skipped) =
            related_library(&dbs, 3, Instant::now() + Duration::from_secs(60), |db| {
                searched.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(2));
                Ok(vec![name(db)])
            });
        assert_eq!(hits, [json!("c00"), json!("c01"), json!("c02")]);
        assert_eq!(skipped, 0);
        assert!(searched.into_inner() < 100);
    }

    #[test]
    fn an_expired_deadline_returns_partial_hits_and_the_skipped_count() {
        let dbs = dbs(100);
        let deadline = Instant::now() + Duration::from_millis(500);
        let (hits, skipped) = related_library(&dbs, 1000, deadline, |db| {
            while Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(vec![name(db)])
        });
        assert!(!hits.is_empty() && skipped > 0, "{} {skipped}", hits.len());
        assert_eq!(hits.len() + skipped, dbs.len());
        assert_eq!(hits[0], json!("c00"));

        let (hits, skipped) = related_library(&dbs, 3, Instant::now(), |db| Ok(vec![name(db)]));
        assert_eq!((hits.len(), skipped), (0, dbs.len()));
    }

    #[test]
    fn every_worker_thread_searches_ready_only_and_bulk_only_past_the_cache() {
        for n in [1, footnote_search::lexical::MAX_OPEN + 8] {
            let (hits, _) =
                related_library(&dbs(n), n, Instant::now() + Duration::from_secs(60), |_| {
                    Ok(vec![json!([
                        footnote_search::lexical::is_ready_only(),
                        footnote_search::lexical::is_bulk_scan(),
                    ])])
                });
            let bulk = n >= footnote_search::lexical::MAX_OPEN;
            assert_eq!(hits, vec![json!([true, bulk]); n]);
        }
        assert!(!footnote_search::lexical::is_ready_only());
    }
}

#[cfg(all(test, feature = "library"))]
pub(super) fn best(hits: Vec<Ranked>, limit: usize) -> Vec<Value> {
    best_ranked(hits, limit)
        .into_iter()
        .map(|h| h.hit)
        .collect()
}

#[cfg(feature = "library")]
pub(super) fn library(
    state: &Path,
    query: &str,
    limit: usize,
    models: &SearchModels,
    timing: &FindTiming,
    allow_live_fetch: bool,
) -> Value {
    if let Some(v) = off(state, "library") {
        return v;
    }
    answer("library", || {
        // A corpus deleted since it was indexed is skipped and counted, not reported as an error.
        // Gone or out of reach now (drive or share away): skipped and counted as `missing`, with the same reading as the
        // listing and `prune --missing`.
        let t_pres = timing.start();
        let mut probe = Presence::default();
        let (list, missing): (Vec<PathBuf>, Vec<PathBuf>) = corpora(state)
            .into_iter()
            .partition(|p| probe.of(p) == Some(true));
        FindTiming::add(&timing.presence_scan_us, t_pres);
        if list.is_empty() {
            return Ok(json!({"state": "empty", "results": [], "missing": missing.len()}));
        }
        let (answers, skipped) = fan_out(
            &list,
            search_workers(list.len()),
            std::time::Instant::now() + LIBRARY_DEADLINE,
            usize::MAX,
            |db| search_db(db, query, limit, models, false, Some(timing)),
            |_| 0,
        );
        let mut found: Vec<(&PathBuf, Result<Vec<Value>>)> = list.iter().zip(answers).collect();
        // Fetch on miss: no corpus has a strong passage, so the missing pages of the cached docs sites are fetched live and the
        // query is searched once more (see miss.rs). With many corpora a live fetch walks the sites one after the other, so it
        // is kept for a library that came up short and goes to the (at most two) corpora the query names (#670).
        let mut live = Vec::new();
        let hits: usize = found
            .iter()
            .filter_map(|(_, r)| r.as_ref().ok())
            .map(Vec::len)
            .sum();
        // FOOTNOTE_NO_LIVE_FETCH=1 or `library.crawler_enabled = false` keeps search strictly offline.
        // A search the deadline cut is already slow, and what it left out may hold the answer: fetch nothing.
        if allow_live_fetch
            && skipped == 0
            && std::env::var_os("FOOTNOTE_NO_LIVE_FETCH").is_none()
            && may_rescue(list.len(), hits, limit)
            && found
                .iter()
                .all(|(_, r)| r.as_ref().is_ok_and(|h| crate::miss::weak(query, h)))
            && crate::docs::crawler_enabled(state)
        {
            let mut tried = 0;
            for (db, r) in &mut found {
                let room = crate::miss::CAP - live.len();
                if room == 0 || tried == MAX_RESCUED {
                    break;
                }
                if list.len() > RESCUE_ALL && !crate::miss::names(db, query) {
                    continue;
                }
                tried += 1;
                let urls = crate::miss::rescue(db, query, room);
                if !urls.is_empty() {
                    *r = search_db(db, query, limit, models, false, Some(timing));
                    live.extend(urls);
                }
            }
        }
        let t_merge = timing.start();
        let (mut ranked, mut problems, mut hit_dbs) = (Vec::new(), Vec::new(), Vec::new());
        for (corpus, (db, found)) in found.into_iter().enumerate() {
            match found {
                Ok(hits) => {
                    if !hits.is_empty() {
                        hit_dbs.push(db);
                    }
                    ranked.extend(hits.into_iter().enumerate().map(|(pos, hit)| Ranked {
                        score: hit["fusion_score"].as_f64(),
                        pos,
                        corpus,
                        hit,
                    }));
                }
                Err(e) => problems.push(json!({"source": db, "error": format!("{e:#}")})),
            }
        }
        let t_rec = timing.start();
        record_searched(state, &hit_dbs);
        FindTiming::add(&timing.record_searched_us, t_rec);
        let results: Vec<Value> = best_ranked(ranked, limit)
            .into_iter()
            .map(|r| {
                let db = list[r.corpus].as_path();
                let h = r.hit;
                json!({
                    "id": h["id"],
                    "title": text(if h["heading"].is_string() { &h["heading"] } else { &h["path"] }, 200),
                    "detail": format!("{}:{}", text(&h["path"], 400), h["line"].as_i64().unwrap_or(0)),
                    "snippet": text(if h["text"].is_string() { &h["text"] } else { &h["snippet"] }, 300),
                    "source": db,
                })
            })
            .collect();
        let state = if !results.is_empty() {
            "ok"
        } else if !problems.is_empty() && problems.len() == list.len() - skipped {
            "error"
        } else {
            "nothing_found"
        };
        let mut v = json!({"state": state, "results": results, "corpora": list.len(), "missing": missing.len(), "problems": problems});
        if skipped > 0 {
            v["skipped"] = json!(skipped);
        }
        if !live.is_empty() {
            v["live_fetch"] = json!({
                "note": format!("Live fetch: the cached docs had no strong match for this query, so Footnote fetched {} page(s) from the docs site and searched again.", live.len()),
                "pages": live,
            });
        }
        FindTiming::add(&timing.merge_and_render_us, t_merge);
        Ok(v)
    })
}

#[cfg(not(feature = "library"))]
pub(super) fn library(_: &Path, _: &str, _: usize, _: &FindTiming, _: bool) -> Value {
    not_built("library")
}

#[cfg(feature = "code")]
pub(super) fn code(state: &Path, query: &str, limit: usize, timing: &FindTiming) -> Value {
    if let Some(v) = off(state, "code") {
        return v;
    }
    answer("code", || {
        let t_code = timing.start();
        // Code looks symbols up by exact or qualified name (`Foo::bar`, `Session.mount`), so a prose phrase cannot match one (#345).
        let segments: Vec<&str> = query.split("::").flat_map(|s| s.split('.')).collect();
        let valid_ident =
            |s: &str| !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || c == '_');
        if segments.is_empty() || !segments.iter().all(|s| valid_ident(s)) {
            FindTiming::add(&timing.code_search_us, t_code);
            return Ok(json!({"state": "not_a_symbol", "results": []}));
        }
        let symbol = *segments.last().unwrap_or(&query);
        let qualifier = (segments.len() > 1).then(|| segments[..segments.len() - 1].join("::"));
        let mut graphs: Vec<PathBuf> = std::fs::read_dir(state.join("code"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "db"))
            .collect();
        // `read_dir` order is the file system's: sort, so the same graphs give the same answer on every run.
        graphs.sort();
        if graphs.is_empty() {
            FindTiming::add(&timing.code_search_us, t_code);
            return Ok(json!({"state": "empty", "results": []}));
        }
        let mut results = Vec::new();
        // The graphs are searched at once, each on its own connection; the answers are read in the graphs' order.
        let resident = crate::app::reader_pool::enabled();
        let paths: Vec<&Path> = graphs.iter().map(PathBuf::as_path).collect();
        let lookups = super::corpora::map_parallel(&paths, |g| {
            if footnote_core::no_links(g).is_err() {
                return None;
            }
            if resident {
                // The pool opens a fresh connection, and keeps none, while the graph is being rebuilt.
                crate::code_pool::global_pool()
                    .with_conn(g, |conn| {
                        footnote_code::lookup_summary_in(conn, symbol, limit)
                    })
                    .ok()
            } else {
                footnote_code::lookup_summary(g, symbol, limit).ok()
            }
        });
        for v in lookups {
            // A graph that cannot be read is skipped: one stale project must not hide the others.
            let Some(v) = v else {
                continue;
            };
            for s in v["symbols"].as_array().into_iter().flatten() {
                if let Some(ref q) = qualifier {
                    let ql = q.to_ascii_lowercase();
                    let hay = format!(
                        "{} {} {}",
                        text(&s["path"], 400),
                        text(&s["signature"], 300),
                        text(&s["name"], 200)
                    )
                    .to_ascii_lowercase();
                    if !hay.contains(&ql) && !ql.split("::").any(|part| hay.contains(part)) {
                        continue;
                    }
                }
                results.push(json!({
                    "title": format!("{} {}", text(&s["kind"], 20), text(&s["name"], 200)),
                    "detail": format!("{}:{}", text(&s["path"], 400), s["lines"][0].as_i64().unwrap_or(0)),
                    "snippet": text(&s["signature"], 300), "source": v["root"],
                    "references": s["references"],
                }));
            }
        }
        results.truncate(limit);
        FindTiming::add(&timing.code_search_us, t_code);
        Ok(
            json!({"state": if results.is_empty() { "nothing_found" } else { "ok" }, "results": results}),
        )
    })
}

#[cfg(not(feature = "code"))]
pub(super) fn code(_: &Path, _: &str, _: usize, _: &FindTiming) -> Value {
    not_built("code")
}

#[cfg(all(test, any(feature = "memory", feature = "library", feature = "code")))]
mod switch_tests {
    use super::*;

    #[test]
    fn on_uses_policy_bool_switch_and_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();

        for product in ["memory", "library", "code"] {
            assert!(on(state, product), "{product} default should be true");
            let file = state.join(format!("{product}.json"));

            std::fs::write(&file, r#"{"enabled": true}"#).unwrap();
            assert!(on(state, product));

            std::fs::write(&file, r#"{"enabled": false}"#).unwrap();
            assert!(!on(state, product));

            std::fs::write(&file, r#"{"enabled": "false"}"#).unwrap();
            assert!(!on(state, product), "non-bool enabled must fail closed");

            std::fs::write(&file, "{bad").unwrap();
            assert!(!on(state, product), "malformed config must fail closed");
        }

        let real = dir.path().join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("memory.json"), r#"{"enabled": true}"#).unwrap();
        let linked = dir.path().join("linked");
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&linked)
                .arg(&real)
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J failed");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&real, &linked).unwrap();
        }
        assert!(!on(&linked, "memory"), "linked config must fail closed");
    }

    #[cfg(feature = "code")]
    #[test]
    fn code_truncates_merged_results_to_limit() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let code_dir = state.join("code");
        std::fs::create_dir_all(&code_dir).unwrap();
        for name in ["a", "b"] {
            let repo = dir.path().join(name);
            std::fs::create_dir_all(&repo).unwrap();
            std::fs::write(
                repo.join("a.js"),
                "export function sharedFn(x) { return x; }\n",
            )
            .unwrap();
            footnote_code::index(&repo, &code_dir.join(format!("{name}.db"))).unwrap();
        }
        let timing = FindTiming::from_env();
        let one = code(&state, "sharedFn", 1, &timing);
        let r1 = one["results"].as_array().unwrap();
        assert_eq!(one["state"], "ok");
        assert_eq!(r1.len(), 1);
        assert!(r1[0]["source"].as_str().unwrap().ends_with("a"));

        let two = code(&state, "sharedFn", 2, &timing);
        assert_eq!(two["results"].as_array().unwrap().len(), 2);
    }
}
