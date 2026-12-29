//! Automatic library documentation discovery and polite queuing after `code-index` (#633).
//!
//! 1. Offline: `code-index` runs `stack` detection with zero network calls. On a project's first run (when
//!    `library.auto_docs` is `true`), it stores a pending prompt with the detected libraries and registry/docs hosts.
//! 2. Consent: the user answers once (`footnote docs auto --yes <project>` / `--no <project>`, or in the Launcher).
//!    After "yes", future `code-index` runs queue newly detected uncached libraries without asking again.
//! 3. Resolution & ingest: resolves docs URLs from crates.io, PyPI, and npm, skips already-cached
//!    `(site, version)` corpora, and hands uncached targets to `crawl::crawl` (which discovers `llms.txt` / `/llms.txt`
//!    safely with SSRF validation and `robots.txt`) most-imported first, then background embedding (#628).

use crate::docs::{self, Add, IngestTarget};
use crate::stack::{self, Lib};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

mod registry;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Store {
    #[serde(default)]
    projects: BTreeMap<String, ProjectState>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ProjectState {
    root: String,
    name: String,
    /// `None` = pending first-time prompt, `Some(true)` = approved, `Some(false)` = declined.
    consent: Option<bool>,
    #[serde(default)]
    libraries: Vec<Value>,
    #[serde(default)]
    hosts: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending_hosts: Vec<String>,
    #[serde(default)]
    updated_unix: u64,
    #[serde(default)]
    last_run: Option<Value>,
}

fn store_path(state: &Path) -> PathBuf {
    state.join("docs").join("auto.json")
}

fn load_store_strict(state: &Path) -> Result<Store> {
    use anyhow::Context;
    let path = store_path(state);
    match footnote_core::bounded_read(&path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))
        }
        Err(e)
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(Store::default())
        }
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

fn load_store(state: &Path) -> Store {
    load_store_strict(state).unwrap_or_default()
}

fn save_store(state: &Path, store: &Store) -> Result<()> {
    // Temporary file, then an atomic replace that waits out a Windows sharing violation while the Launcher reads the store.
    crate::atomic::write_bytes_atomic(&store_path(state), &serde_json::to_vec_pretty(store)?)
}

fn with_store_locked<T>(
    state: &Path,
    f: impl FnOnce(&mut Store) -> Result<(bool, T)>,
) -> Result<T> {
    let path = store_path(state);
    let lock_path = path.with_extension("json.lock");
    footnote_core::no_links(&path)?;
    footnote_core::no_links(&lock_path)?;
    if let Some(dir) = path.parent() {
        footnote_core::state::ensure_private_dir(dir)?;
    }
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)?;
    lock.lock()?;
    let mut store = load_store_strict(state)?;
    let (changed, out) = f(&mut store)?;
    if changed {
        save_store(state, &store)?;
    }
    Ok(out)
}

fn project_name(root: &Path) -> String {
    root.file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| root.to_string_lossy().into_owned())
}

fn key_for(root: &Path) -> String {
    let abs = crate::app::canonical(root).unwrap_or_else(|_| root.to_path_buf());
    let s = abs.to_string_lossy();
    #[cfg(windows)]
    {
        s.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        s.into_owned()
    }
}

fn fold_project_key(store: &mut Store, key: &str) {
    #[cfg(windows)]
    if !store.projects.contains_key(key)
        && let Some(old_key) = legacy_project_key(store, key).map(str::to_string)
        && let Some(mut entry) = store.projects.remove(&old_key)
    {
        entry.root = key.to_string();
        store.projects.insert(key.to_string(), entry);
    }
    #[cfg(not(windows))]
    let _ = (store, key);
}

#[cfg(windows)]
fn legacy_project_key<'a>(store: &'a Store, key: &str) -> Option<&'a str> {
    store
        .projects
        .keys()
        .find(|old| old.eq_ignore_ascii_case(key) || old.to_lowercase() == key)
        .map(String::as_str)
}

fn resolve_project_root(state: &Path, project: &str) -> Result<PathBuf> {
    let candidate = Path::new(project);
    if candidate.is_dir() {
        return crate::app::canonical(candidate);
    }
    let store = load_store(state);
    if let Some(entry) = store
        .projects
        .values()
        .find(|p| p.root == project || p.name.eq_ignore_ascii_case(project))
    {
        let p = PathBuf::from(&entry.root);
        if p.is_dir() {
            return Ok(p);
        }
    }
    #[cfg(feature = "memory")]
    if let Ok(list) = crate::projects::list(state, true)
        && let Some(arr) = list["projects"].as_array()
        && let Some(found) = arr.iter().find(|p| {
            p["name"]
                .as_str()
                .is_some_and(|n| n.eq_ignore_ascii_case(project))
                || p["path"].as_str() == Some(project)
        })
        && let Some(path) = found["path"].as_str()
    {
        let p = PathBuf::from(path);
        if p.is_dir() {
            return crate::app::canonical(&p);
        }
    }
    bail!("unknown project `{project}` (pass an existing folder path or indexed project name)")
}

/// Resolve documentation hosts for uncached libraries and combine them with registry hosts.
#[expect(
    clippy::type_complexity,
    reason = "internal helper returning hosts, per-lib doc hosts, and pre-resolved URLs"
)]
fn resolve_hosts_for_libs(
    state: &Path,
    libs: &[Lib],
    npm_url: Option<&str>,
) -> Result<(
    Vec<String>,
    Vec<Option<String>>,
    BTreeMap<usize, std::result::Result<String, String>>,
)> {
    let mut hosts = BTreeSet::new();
    let mut uncached_indices = Vec::new();
    let mut uncached_libs = Vec::new();
    for (i, l) in libs.iter().enumerate() {
        let base = registry::registry_base_with(&l.eco, npm_url);
        if let Some(h) = registry::host_of(&base) {
            hosts.insert(h);
        }
        if l.eco == "cargo" && std::env::var_os("FOOTNOTE_CRATES_IO_URL").is_none() {
            hosts.insert("docs.rs".to_string());
        }
        if cached_key(state, l, libs)?.is_none() {
            uncached_indices.push(i);
            uncached_libs.push(l);
        }
    }
    let mut doc_hosts = vec![None; libs.len()];
    let mut pre_resolved = BTreeMap::new();
    if !uncached_libs.is_empty() {
        let agent = registry::http_agent(false);
        let outcomes = registry::resolve_all(&agent, uncached_libs, npm_url);
        for (idx, outcome) in uncached_indices.into_iter().zip(outcomes) {
            if let Ok(url) = &outcome
                && let Some(h) = registry::host_of(url)
            {
                hosts.insert(h.clone());
                doc_hosts[idx] = Some(h);
            }
            pre_resolved.insert(idx, outcome);
        }
    }
    Ok((hosts.into_iter().collect(), doc_hosts, pre_resolved))
}

/// Offline: compute the registry/docs hosts that would be contacted for `libs`.
fn hosts_for_libs(libs: &[Lib]) -> Vec<String> {
    hosts_for_libs_with(libs, None)
}

fn hosts_for_libs_with(libs: &[Lib], npm_url: Option<&str>) -> Vec<String> {
    let mut hosts = BTreeSet::new();
    for l in libs {
        let base = registry::registry_base_with(&l.eco, npm_url);
        if let Some(h) = registry::host_of(&base) {
            hosts.insert(h);
        }
        if l.eco == "cargo" && std::env::var_os("FOOTNOTE_CRATES_IO_URL").is_none() {
            hosts.insert("docs.rs".to_string());
        }
    }
    hosts.into_iter().collect()
}

fn lib_json_with_host(l: &Lib, docs_host: Option<&str>) -> Value {
    let mut v = lib_json(l);
    if let Some(h) = docs_host
        && let Some(obj) = v.as_object_mut()
    {
        obj.insert("docs_host".into(), json!(h));
    }
    v
}

fn lib_json(l: &Lib) -> Value {
    json!({
        "name": l.name,
        "version": l.version,
        "exact": l.exact,
        "ecosystem": l.eco,
        "source": l.source,
    })
}

/// PEP 503 canonicalization: lowercase and collapse runs of `-`, `_`, and `.` to a single `-`.
fn normalize_pypi_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_dash = false;
    for c in raw.chars().flat_map(char::to_lowercase) {
        if matches!(c, '-' | '_' | '.') {
            if !prev_dash {
                out.push('-');
                prev_dash = true;
            }
        } else {
            out.push(c);
            prev_dash = false;
        }
    }
    out
}

/// The docs cache site of `l`: qualified by ecosystem so cargo `uuid` and npm `uuid` never share a corpus (#529).
/// Cargo keeps the `docsrs-` convention; scoped npm names get their suffix during normalization.
fn cache_key(l: &Lib) -> (String, String) {
    let name = docs::safe("site", &l.name).unwrap_or_else(|_| l.name.clone());
    let site = match l.eco.as_str() {
        "cargo" => format!("docsrs-{name}"),
        "npm" if name.starts_with('@') => name,
        "pypi" => format!("{}-pypi", normalize_pypi_name(&name)),
        // `github.com/foo/bar-baz` and `github.com/foo-bar/baz` flatten to one `safe()` name: hash the raw path (#1124).
        "go" if l.name.contains('/') => {
            let short: String = name.chars().take(64).collect();
            format!(
                "{short}-{}-go",
                &footnote_core::hash(l.name.as_bytes())[..16]
            )
        }
        eco => format!("{name}-{eco}"),
    };
    (site, cache_version(l))
}

fn cache_version(l: &Lib) -> String {
    match l.version.as_deref() {
        Some(v) if l.exact && !v.is_empty() => {
            docs::safe("version", v).unwrap_or_else(|_| "latest".into())
        }
        _ => "latest".to_string(),
    }
}

/// Where `l`'s corpus already is, if anywhere: its own key, else a corpus cached under the bare name before the key
/// carried the ecosystem. That old corpus has no recorded origin, so it only counts for a name no other detected
/// library shares across ecosystems; otherwise it could be the twin's docs. shortcut: a bare-name corpus built from
/// another project's twin is still trusted for a project without one; upgrade when the origin is stored per corpus.
fn cached_key(state: &Path, l: &Lib, libs: &[Lib]) -> Result<Option<(String, String)>> {
    let key = cache_key(l);
    if docs::is_cached(state, &key.0, &key.1)? {
        return Ok(Some(key));
    }
    // Flattened scoped sites are still addressable by their stored site names. Their directories
    // cannot identify the original package, even when this project only declares one candidate.
    if (l.eco == "npm" && l.name.starts_with('@')) || (l.eco == "go" && l.name.contains('/')) {
        return Ok(None);
    }
    let safe_name = docs::safe("site", &l.name).unwrap_or_else(|_| l.name.clone());
    // Reuse a corpus cached before PyPI keys collapsed `-`, `_`, and `.` runs (#1200).
    if l.eco == "pypi" {
        let legacy_pypi = (format!("{safe_name}-pypi"), key.1.clone());
        if legacy_pypi.0 != key.0 && docs::is_cached(state, &legacy_pypi.0, &legacy_pypi.1)? {
            return Ok(Some(legacy_pypi));
        }
    }
    let twin = libs.iter().any(|o| o.name == l.name && o.eco != l.eco);
    let legacy = (safe_name, key.1);
    Ok((!twin && docs::is_cached(state, &legacy.0, &legacy.1)?).then_some(legacy))
}

fn status_str(consent: Option<bool>) -> &'static str {
    match consent {
        None => "pending",
        Some(true) => "yes",
        Some(false) => "no",
    }
}

fn prompt_for_library_count(count: usize) -> String {
    format!(
        "Fetch docs for {count} {}?",
        if count == 1 { "library" } else { "libraries" }
    )
}

/// Called right after a successful `footnote code-index`:
/// - When `library.auto_docs == false`: returns `{"status": "disabled"}` with zero network calls.
/// - Runs offline `stack` detection (`src/stack.rs`).
/// - On first sight (`consent == None`): stores pending prompt with libraries + hosts, returns `status: "ask"`, 0 network calls.
/// - On `consent == Some(false)`: returns `status: "declined"`, 0 network calls.
/// - On `consent == Some(true)`: resolves and queues newly detected uncached libraries without re-asking.
pub(crate) fn on_code_index(state: &Path, root: &Path) -> Result<Value> {
    if !docs::crawler_enabled(state) {
        return Ok(json!({"status": "disabled", "reason": "crawler_disabled"}));
    }
    if !docs::auto_enabled(state) {
        return Ok(json!({"status": "disabled"}));
    }
    let root = crate::app::canonical(root)?;
    let key = key_for(&root);
    let libs = stack::detected_libs(&root)?;
    if libs.is_empty() {
        return Ok(json!({"status": "no_libraries"}));
    }
    let hosts = hosts_for_libs(&libs);
    let lib_values: Vec<Value> = libs.iter().map(lib_json).collect();

    let existing_consent = with_store_locked(state, |store| {
        fold_project_key(store, &key);
        let consent = store.projects.get(&key).and_then(|p| p.consent);
        match consent {
            None => {
                store.projects.insert(
                    key.clone(),
                    ProjectState {
                        root: key.clone(),
                        name: project_name(&root),
                        consent: None,
                        libraries: lib_values.clone(),
                        hosts: hosts.clone(),
                        pending_hosts: Vec::new(),
                        updated_unix: footnote_core::now_secs(),
                        last_run: None,
                    },
                );
                Ok((true, None))
            }
            Some(false) => {
                if let Some(entry) = store.projects.get_mut(&key) {
                    entry.libraries = lib_values.clone();
                    entry.hosts = hosts.clone();
                    entry.updated_unix = footnote_core::now_secs();
                    Ok((true, Some(false)))
                } else {
                    Ok((false, Some(false)))
                }
            }
            Some(true) => Ok((false, Some(true))),
        }
    })?;

    match existing_consent {
        None => Ok(json!({
            "status": "ask",
            "project": key,
            "name": project_name(&root),
            "count": libs.len(),
            "prompt": prompt_for_library_count(libs.len()),
            "libraries": lib_values,
            "hosts": hosts,
            "next": format!("footnote docs auto --yes {}", key),
        })),
        Some(false) => Ok(json!({"status": "declined", "project": key})),
        Some(true) => sync_approved(
            state,
            &root,
            &libs,
            &Add {
                url: None,
                from: None,
                site: None,
                version: None,
                max_pages: 1000,
                models: &[],
                no_embed: false,
                force: false,
            },
        ),
    }
}

/// `footnote docs auto` CLI entrypoint.
pub fn run(state: &Path, project: Option<&str>, yes: bool, no: bool, a: &Add) -> Result<Value> {
    run_with(state, project, yes, no, a, None)
}

fn run_with(
    state: &Path,
    project: Option<&str>,
    yes: bool,
    no: bool,
    a: &Add,
    npm_url: Option<&str>,
) -> Result<Value> {
    let enabled = docs::auto_enabled(state);
    let crawler_enabled = docs::crawler_enabled(state);
    let Some(project_arg) = project else {
        let store = load_store(state);
        let projects: Vec<Value> = store
            .projects
            .values()
            .map(|p| {
                json!({
                    "root": p.root,
                    "name": p.name,
                    "consent": status_str(p.consent),
                    "libraries": p.libraries,
                    "hosts": p.hosts,
                    "pending_hosts": p.pending_hosts,
                    "updated_unix": p.updated_unix,
                    "last_run": p.last_run,
                })
            })
            .collect();
        return Ok(json!({
            "enabled": enabled,
            "crawler_enabled": crawler_enabled,
            "projects": projects,
        }));
    };

    let root = resolve_project_root(state, project_arg)?;
    let key = key_for(&root);
    let libs = stack::detected_libs(&root)?;

    if no {
        let hosts = hosts_for_libs_with(&libs, npm_url);
        let lib_values: Vec<Value> = libs.iter().map(lib_json).collect();
        with_store_locked(state, |store| {
            fold_project_key(store, &key);
            let last_run = store.projects.get(&key).and_then(|p| p.last_run.clone());
            store.projects.insert(
                key.clone(),
                ProjectState {
                    root: key.clone(),
                    name: project_name(&root),
                    consent: Some(false),
                    libraries: lib_values.clone(),
                    hosts: hosts.clone(),
                    pending_hosts: Vec::new(),
                    updated_unix: footnote_core::now_secs(),
                    last_run,
                },
            );
            Ok((true, ()))
        })?;
        return Ok(json!({
            "status": "declined",
            "enabled": enabled,
            "crawler_enabled": crawler_enabled,
            "project": key,
            "name": project_name(&root),
            "libraries": lib_values,
            "hosts": hosts,
        }));
    }

    if yes && !crawler_enabled {
        anyhow::bail!(
            "web crawler is disabled (`library.crawler_enabled = false`); turn it on in Library to fetch online docs"
        );
    }

    if !enabled {
        return Ok(json!({
            "status": "disabled",
            "enabled": false,
            "crawler_enabled": crawler_enabled,
            "project": key,
            "name": project_name(&root),
        }));
    }

    let store_snapshot = load_store_strict(state)?;
    #[cfg(windows)]
    let existing = store_snapshot.projects.get(&key).or_else(|| {
        legacy_project_key(&store_snapshot, &key).and_then(|old| store_snapshot.projects.get(old))
    });
    #[cfg(not(windows))]
    let existing = store_snapshot.projects.get(&key);
    let consent = existing.and_then(|p| p.consent);

    let (hosts, doc_hosts, pre_resolved) = if crawler_enabled && (yes || consent != Some(false)) {
        resolve_hosts_for_libs(state, &libs, npm_url)?
    } else {
        (
            hosts_for_libs_with(&libs, npm_url),
            vec![None; libs.len()],
            BTreeMap::new(),
        )
    };
    let lib_values: Vec<Value> = libs
        .iter()
        .zip(&doc_hosts)
        .map(|(l, h)| lib_json_with_host(l, h.as_deref()))
        .collect();

    let previously_shown: BTreeSet<String> = existing
        .map(|p| {
            p.hosts
                .iter()
                .chain(&p.pending_hosts)
                .map(|h| normalize_host(h))
                .collect()
        })
        .unwrap_or_else(|| {
            hosts_for_libs_with(&libs, npm_url)
                .iter()
                .map(|h| normalize_host(h))
                .collect()
        });

    if yes {
        let pending: BTreeSet<String> = hosts
            .iter()
            .map(|h| normalize_host(h))
            .filter(|h| !previously_shown.contains(h))
            .collect();
        let accepted = with_store_locked(state, |store| {
            fold_project_key(store, &key);
            let current = store.projects.get(&key);
            if consent != Some(false) && current.is_some_and(|p| p.consent == Some(false)) {
                return Ok((false, false));
            }
            let last_run = current.and_then(|p| p.last_run.clone());
            store.projects.insert(
                key.clone(),
                ProjectState {
                    root: key.clone(),
                    name: project_name(&root),
                    consent: Some(true),
                    libraries: lib_values,
                    hosts: previously_shown.into_iter().collect(),
                    pending_hosts: pending.into_iter().collect(),
                    updated_unix: footnote_core::now_secs(),
                    last_run,
                },
            );
            Ok((true, true))
        })?;
        if !accepted {
            return Ok(json!({"status": "declined", "project": key}));
        }
        return sync_approved_with(state, &root, &libs, a, Some(&pre_resolved), npm_url);
    }

    // Persist only hosts actually shown in this preview, without changing an approved list.
    let (shown_hosts, pending_hosts, current_consent, last_run) =
        with_store_locked(state, |store| {
            fold_project_key(store, &key);
            let entry = store
                .projects
                .entry(key.clone())
                .or_insert_with(|| ProjectState {
                    root: key.clone(),
                    name: project_name(&root),
                    consent: None,
                    libraries: lib_values.clone(),
                    hosts: hosts_for_libs_with(&libs, npm_url),
                    pending_hosts: Vec::new(),
                    updated_unix: footnote_core::now_secs(),
                    last_run: None,
                });
            if entry.consent != Some(false) {
                let approved: BTreeSet<String> =
                    entry.hosts.iter().map(|h| normalize_host(h)).collect();
                let mut pending: BTreeSet<String> = entry
                    .pending_hosts
                    .iter()
                    .map(|h| normalize_host(h))
                    .collect();
                pending.extend(
                    hosts
                        .iter()
                        .map(|h| normalize_host(h))
                        .filter(|h| !approved.contains(h)),
                );
                entry.pending_hosts = pending.into_iter().collect();
                entry.libraries = lib_values.clone();
                entry.updated_unix = footnote_core::now_secs();
            }
            Ok((
                true,
                (
                    entry.hosts.clone(),
                    entry.pending_hosts.clone(),
                    entry.consent,
                    entry.last_run.clone(),
                ),
            ))
        })?;
    Ok(json!({
        "status": status_str(current_consent), "enabled": enabled, "crawler_enabled": crawler_enabled,
        "project": key, "name": project_name(&root), "count": libs.len(),
        "prompt": prompt_for_library_count(libs.len()), "libraries": lib_values,
        "hosts": shown_hosts, "pending_hosts": pending_hosts, "last_run": last_run,
    }))
}

fn normalize_host(host: &str) -> String {
    let host = host.to_ascii_lowercase();
    if let Some((name, port)) = host.rsplit_once(':')
        && port.parse::<u16>().is_ok()
    {
        return format!("{}:{port}", name.trim_end_matches('.'));
    }
    host.trim_end_matches('.').to_string()
}

fn sync_approved(state: &Path, root: &Path, libs: &[Lib], a: &Add) -> Result<Value> {
    sync_approved_with(state, root, libs, a, None, None)
}

fn sync_approved_with(
    state: &Path,
    root: &Path,
    libs: &[Lib],
    a: &Add,
    pre_resolved: Option<&BTreeMap<usize, std::result::Result<String, String>>>,
    npm_url: Option<&str>,
) -> Result<Value> {
    let key = key_for(root);
    let preserved_hosts: Vec<String> = with_store_locked(state, |store| {
        fold_project_key(store, &key);
        Ok((
            false,
            store
                .projects
                .get(&key)
                // Hosts count as approved only while the project's consent is a recorded yes.
                .filter(|p| p.consent == Some(true))
                .map(|p| p.hosts.clone())
                .unwrap_or_default(),
        ))
    })?;
    let approved_hosts: BTreeSet<String> =
        preserved_hosts.iter().map(|h| normalize_host(h)).collect();

    let mut cached = Vec::new();
    let mut uncached = Vec::new();
    for (idx, l) in libs.iter().enumerate() {
        if let Some((site, version)) = cached_key(state, l, libs)? {
            cached.push(json!({
                "name": l.name,
                "ecosystem": l.eco,
                "site": site,
                "version": version,
            }));
        } else {
            let (site, version) = cache_key(l);
            uncached.push((idx, l, site, version));
        }
    }

    let mut doc_hosts: Vec<Option<String>> = vec![None; libs.len()];
    let mut skipped = Vec::new();
    let mut discovered = BTreeSet::new();
    let mut resolvable = Vec::new();
    for (idx, l, site, version) in uncached {
        let reg_host = registry::host_of(&registry::registry_base_with(&l.eco, npm_url));
        if reg_host
            .as_ref()
            .is_some_and(|h| approved_hosts.contains(h))
        {
            resolvable.push((idx, l, site, version));
        } else {
            if let Some(host) = &reg_host {
                discovered.insert(normalize_host(host));
            }
            skipped.push(json!({
                "name": l.name,
                "ecosystem": l.eco,
                "version": l.version,
                "host": reg_host,
                "reason": format!(
                    "registry host `{}` is not in approved hosts; run `footnote docs auto --yes` to approve",
                    reg_host.as_deref().unwrap_or("unknown")
                ),
            }));
        }
    }

    let mut resolved: Vec<(String, String, String, String)> = Vec::new();
    if !resolvable.is_empty() {
        let mut need_resolve = Vec::new();
        for (pos, (_, l, _, _)) in resolvable.iter().enumerate() {
            let idx = resolvable[pos].0;
            if !pre_resolved.is_some_and(|m| m.contains_key(&idx)) {
                need_resolve.push((pos, *l));
            }
        }
        let mut fetched: BTreeMap<usize, std::result::Result<String, String>> = BTreeMap::new();
        if !need_resolve.is_empty() {
            let agent = registry::http_agent(false);
            let outcomes = registry::resolve_all(
                &agent,
                need_resolve.iter().map(|(_, l)| *l).collect(),
                npm_url,
            );
            for ((pos, _), outcome) in need_resolve.into_iter().zip(outcomes) {
                fetched.insert(pos, outcome);
            }
        }
        for (pos, (idx, l, site, version)) in resolvable.into_iter().enumerate() {
            let outcome = if let Some(o) = pre_resolved.and_then(|m| m.get(&idx)) {
                o.clone()
            } else {
                fetched
                    .remove(&pos)
                    .unwrap_or_else(|| Err("resolution missing".to_string()))
            };
            match outcome {
                Ok(url) => {
                    let host = registry::host_of(&url);
                    doc_hosts[idx] = host.clone();
                    if host.as_ref().is_some_and(|h| approved_hosts.contains(h)) {
                        resolved.push((url, site, version, l.name.clone()));
                    } else {
                        if let Some(host) = &host {
                            discovered.insert(normalize_host(host));
                        }
                        skipped.push(json!({
                            "name": l.name,
                            "ecosystem": l.eco,
                            "version": l.version,
                            "host": host,
                            "reason": format!(
                                "host `{}` is not in approved hosts; run `footnote docs auto --yes` to approve",
                                host.as_deref().unwrap_or("unknown")
                            ),
                        }));
                    }
                }
                Err(reason) => skipped.push(json!({
                    "name": l.name,
                    "ecosystem": l.eco,
                    "version": l.version,
                    "reason": reason,
                })),
            }
        }
    }
    let lib_values: Vec<Value> = libs
        .iter()
        .zip(&doc_hosts)
        .map(|(l, h)| lib_json_with_host(l, h.as_deref()))
        .collect();

    let ingest_report = if resolved.is_empty() {
        json!({"libraries": [], "embedding": "nothing to embed"})
    } else {
        let targets: Vec<IngestTarget<'_>> = resolved
            .iter()
            .map(|(url, site, version, name)| IngestTarget {
                url: url.as_str(),
                site: Some(site.as_str()),
                version: Some(version.as_str()),
                library: Some(name.as_str()),
                pin_host: true,
            })
            .collect();
        docs::ingest_targets(state, &targets, a, Some(root))?
    };

    let total_quarantined: u64 = ingest_report["libraries"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|lib| lib["quarantined"].as_u64())
        .sum();
    let status = if resolved.is_empty() {
        "up_to_date"
    } else {
        "queued"
    };
    let last_run = json!({
        "status": status,
        "cached": cached,
        "skipped": skipped,
        "ingested": ingest_report["libraries"],
        "quarantined": total_quarantined,
        "embedding": ingest_report["embedding"],
    });

    let pending_hosts = with_store_locked(state, |store| {
        fold_project_key(store, &key);
        let current_consent = store.projects.get(&key).and_then(|p| p.consent);
        let entry = store
            .projects
            .entry(key.clone())
            .or_insert_with(|| ProjectState {
                root: key.clone(),
                name: project_name(root),
                consent: Some(true),
                libraries: Vec::new(),
                hosts: preserved_hosts.clone(),
                pending_hosts: Vec::new(),
                updated_unix: 0,
                last_run: None,
            });
        // Never overwrite a concurrent `docs auto --no` opt-out (`Some(false)`) back to `Some(true)`.
        if current_consent != Some(false) {
            entry.consent = Some(true);
        }
        if current_consent != Some(false) {
            let approved: BTreeSet<String> =
                entry.hosts.iter().map(|h| normalize_host(h)).collect();
            let mut pending: BTreeSet<String> = entry
                .pending_hosts
                .iter()
                .map(|h| normalize_host(h))
                .collect();
            pending.extend(discovered.into_iter().filter(|h| !approved.contains(h)));
            entry.pending_hosts = pending
                .into_iter()
                .filter(|h| !approved.contains(h))
                .collect();
        }
        entry.name = project_name(root);
        entry.libraries = lib_values;
        if entry.hosts.is_empty() {
            entry.hosts = preserved_hosts;
        }
        entry.updated_unix = footnote_core::now_secs();
        entry.last_run = Some(last_run.clone());
        Ok((true, entry.pending_hosts.clone()))
    })?;

    Ok(json!({
        "status": status,
        "pending_hosts": pending_hosts,
        "message": if pending_hosts.is_empty() { "No hosts await approval." } else { "Review pending hosts before approving them." },
        "next": if pending_hosts.is_empty() { None } else { Some(format!("footnote docs auto --yes {}", key)) },
        "project": key,
        "name": project_name(root),
        "cached": cached,
        "skipped": skipped,
        "libraries": ingest_report["libraries"],
        "quarantined": total_quarantined,
        "embedding": ingest_report["embedding"],
    }))
}

#[cfg(test)]
mod tests {
    use super::registry::*;
    use super::*;
    use url::Url;

    #[test]
    fn old_project_state_defaults_to_no_pending_hosts() {
        let state: ProjectState = serde_json::from_value(json!({
            "root": "project", "name": "project", "consent": true
        }))
        .unwrap();
        assert!(state.pending_hosts.is_empty());
        assert!(
            serde_json::to_value(state)
                .unwrap()
                .get("pending_hosts")
                .is_none()
        );
        assert_eq!(normalize_host("Example.COM.:8080"), "example.com:8080");
    }

    #[test]
    fn same_name_in_two_ecosystems_gets_two_cache_sites() {
        let cargo = cache_key(&mk_lib("cargo", "uuid", None, false));
        let npm = cache_key(&mk_lib("npm", "uuid", None, false));
        assert_ne!(cargo, npm);
        assert_eq!(cargo.0, "docsrs-uuid");
        assert_eq!(npm.0, "uuid-npm");
    }

    #[test]
    fn go_modules_that_flatten_alike_get_distinct_cache_keys() {
        let a = cache_key(&mk_lib("go", "github.com/foo/bar-baz", None, false));
        let b = cache_key(&mk_lib("go", "github.com/foo-bar/baz", None, false));
        assert_ne!(a, b);
        assert_eq!(
            a,
            cache_key(&mk_lib("go", "github.com/foo/bar-baz", None, false))
        );
        assert!(docs::safe("site", &a.0).is_ok());
    }

    fn put_corpus(state: &Path, site: &str, version: &str) {
        let db = docs::cache_db_path(state, site, version);
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        std::fs::write(db, b"x").unwrap();
    }

    #[test]
    fn scoped_npm_cache_keys_keep_package_identity_across_projects() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let first = mk_lib("npm", "@foo/bar-baz", None, false);
        let second = mk_lib("npm", "@foo-bar/baz", None, false);
        let both = [first.clone(), second.clone()];
        let (first_key, second_key) = (cache_key(&first), cache_key(&second));
        assert_ne!(first_key, second_key);

        for legacy in ["-foo-bar-baz", "-foo-bar-baz-npm"] {
            put_corpus(state, legacy, "latest");
            let (_, _, db) = docs::find_entry(state, legacy, Some("latest")).unwrap();
            assert_eq!(db, docs::cache_db_path(state, legacy, "latest"));
        }
        put_corpus(state, &first_key.0, &first_key.1);
        for libs in [both.as_slice(), std::slice::from_ref(&second)] {
            assert!(cached_key(state, &second, libs).unwrap().is_none());
        }
        put_corpus(state, &second_key.0, &second_key.1);
        for (lib, key) in [(&first, first_key), (&second, second_key)] {
            assert_eq!(cached_key(state, lib, &both).unwrap(), Some(key.clone()));
            assert_eq!(
                cached_key(state, lib, std::slice::from_ref(lib)).unwrap(),
                Some(key)
            );
        }
    }

    #[test]
    fn a_twin_is_cached_only_by_its_own_corpus() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let cargo = mk_lib("cargo", "uuid", None, false);
        let npm = mk_lib("npm", "uuid", None, false);
        let libs = [cargo.clone(), npm.clone()];
        assert!(cached_key(state, &cargo, &libs).unwrap().is_none());
        put_corpus(state, "docsrs-uuid", "latest");
        assert_eq!(
            cached_key(state, &cargo, &libs).unwrap().unwrap().0,
            "docsrs-uuid"
        );
        assert!(cached_key(state, &npm, &libs).unwrap().is_none());
        put_corpus(state, "uuid-npm", "latest");
        assert_eq!(
            cached_key(state, &npm, &libs).unwrap().unwrap().0,
            "uuid-npm"
        );
    }

    #[test]
    fn a_bare_name_cache_still_serves_a_name_without_a_twin() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        put_corpus(state, "uuid", "latest");
        let npm = mk_lib("npm", "uuid", None, false);
        let cargo = mk_lib("cargo", "uuid", None, false);
        assert_eq!(
            cached_key(state, &npm, std::slice::from_ref(&npm))
                .unwrap()
                .unwrap()
                .0,
            "uuid"
        );
        // With a twin the old corpus could belong to either, so neither trusts it.
        let both = [npm.clone(), cargo.clone()];
        assert!(cached_key(state, &npm, &both).unwrap().is_none());
        assert!(cached_key(state, &cargo, &both).unwrap().is_none());
    }

    #[test]
    fn prompt_for_library_count_uses_singular_only_for_one() {
        assert_eq!(prompt_for_library_count(1), "Fetch docs for 1 library?");
        assert_eq!(prompt_for_library_count(0), "Fetch docs for 0 libraries?");
        assert_eq!(prompt_for_library_count(2), "Fetch docs for 2 libraries?");
    }

    #[test]
    fn get_json_refuses_cross_host_redirect_off_registry() {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut c in l.incoming().flatten() {
                let mut buf = [0u8; 2048];
                let _ = c.read(&mut buf);
                let reply = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://localhost:{port}/other\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = c.write_all(reply.as_bytes());
            }
        });
        let agent = registry::http_agent(true);
        let base = Url::parse(&format!("http://127.0.0.1:{port}")).unwrap();
        let err = get_json(
            &agent,
            &Url::parse(&format!("http://127.0.0.1:{port}/api/v1/crates/serde")).unwrap(),
            &base,
            true,
        )
        .unwrap_err();
        assert!(err.contains("cross-host"), "unexpected error: {err}");
    }

    #[test]
    fn get_json_rejects_plain_http_when_not_loopback() {
        let agent = registry::http_agent(false);
        let base = Url::parse("http://crates.io").unwrap();
        let url = Url::parse("http://crates.io/api/v1/crates/serde").unwrap();
        let err = get_json(&agent, &url, &base, false).unwrap_err();
        assert!(
            err.contains("cross-host") || err.contains("unsafe"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn resolve_library_docs_refuses_ssrf_private_and_metadata_urls() {
        assert!(
            validate_resolved_docs_url("http://169.254.169.254/latest/meta-data/".into(), true)
                .is_err()
        );
        assert!(validate_resolved_docs_url("http://10.0.0.1/docs/".into(), true).is_err());
        assert!(validate_resolved_docs_url("http://127.0.0.1:8080/docs/".into(), false).is_err());
        assert!(validate_resolved_docs_url("https://docs.rs/serde/1.0".into(), false).is_ok());
    }

    fn mock_registry(
        routes: Vec<(&'static str, &'static str)>,
        fallback_json: Option<&'static str>,
    ) -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use std::collections::HashMap;
        use std::io::{Read, Write};
        use std::sync::{Arc, Mutex};
        let table: HashMap<String, String> = routes
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let fallback = fallback_json.map(str::to_string);
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let logged = Arc::new(Mutex::new(Vec::new()));
        let seen = logged.clone();
        std::thread::spawn(move || {
            for mut c in l.incoming().flatten() {
                let mut buf = [0u8; 4096];
                let n = c.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                seen.lock().unwrap().push(path.clone());
                let (status, body) = if let Some(b) = table.get(&path) {
                    (200, b.as_bytes().to_vec())
                } else if let Some(b) = fallback.as_ref() {
                    (200, b.as_bytes().to_vec())
                } else {
                    (404, Vec::new())
                };
                let head = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = c.write_all(head.as_bytes());
                let _ = c.write_all(&body);
            }
        });
        (port, logged)
    }

    fn mk_lib(eco: &str, name: &str, version: Option<&str>, exact: bool) -> Lib {
        Lib {
            eco: eco.into(),
            name: name.into(),
            version: version.map(str::to_string),
            exact,
            source: "manifest".into(),
        }
    }

    #[test]
    fn parallel_resolution_keeps_the_order_of_the_libraries() {
        // Go needs no registry call, so this runs offline; a crafted name fails in its own slot.
        let libs: Vec<Lib> = (0..11)
            .map(|i| {
                let name = if i == 6 {
                    "github.com/../evil".to_string()
                } else {
                    format!("github.com/acme/lib{i}")
                };
                mk_lib("go", &name, None, false)
            })
            .collect();
        let got = registry::resolve_all(&registry::http_agent(false), libs.iter().collect(), None);
        assert_eq!(got.len(), libs.len());
        for (i, r) in got.iter().enumerate() {
            if i == 6 {
                assert!(r.is_err(), "{r:?}");
            } else {
                assert!(
                    r.as_ref().unwrap().ends_with(&format!("/acme/lib{i}")),
                    "{r:?}"
                );
            }
        }
        assert!(registry::resolve_all(&registry::http_agent(false), Vec::new(), None).is_empty());
    }

    #[test]
    fn url_builders_encode_and_reject_crafted_segments() {
        let npm_base = Url::parse("https://registry.npmjs.org/").unwrap();
        let npm_url = npm_packument_url(
            &npm_base,
            &mk_lib("npm", "@types/node", Some("20.11.0"), true),
        )
        .unwrap();
        assert_eq!(npm_url.as_str(), "https://registry.npmjs.org/@types%2Fnode");
        assert!(!npm_url.as_str().contains("%252F"));

        let prefixed = Url::parse("http://127.0.0.1:8080/mirror/").unwrap();
        assert_eq!(
            npm_packument_url(
                &prefixed,
                &mk_lib("npm", "@cloudflare/workers-types", None, false)
            )
            .unwrap()
            .as_str(),
            "http://127.0.0.1:8080/mirror/@cloudflare%2Fworkers-types"
        );

        let crates_base = Url::parse("https://crates.io").unwrap();
        let (ver, unv) = crates_io_urls(
            &crates_base,
            &mk_lib("cargo", "serde_json", Some("1.0.120"), true),
        )
        .unwrap();
        assert_eq!(
            ver.unwrap().as_str(),
            "https://crates.io/api/v1/crates/serde_json/1.0.120"
        );
        assert_eq!(unv.as_str(), "https://crates.io/api/v1/crates/serde_json");

        let pypi_base = Url::parse("https://pypi.org/").unwrap();
        let (ver, unv) = pypi_urls(
            &pypi_base,
            &mk_lib("pypi", "zope.interface", Some("6.0"), true),
        )
        .unwrap();
        assert_eq!(
            ver.unwrap().as_str(),
            "https://pypi.org/pypi/zope.interface/6.0/json"
        );
        assert_eq!(unv.as_str(), "https://pypi.org/pypi/zope.interface/json");

        let go_base = Url::parse("https://pkg.go.dev/").unwrap();
        assert_eq!(
            go_docs_url(
                &go_base,
                &mk_lib("go", "github.com/gin-gonic/gin", Some("v1.9.1"), true)
            )
            .unwrap()
            .as_str(),
            "https://pkg.go.dev/github.com/gin-gonic/gin@v1.9.1"
        );
        assert_eq!(
            go_docs_url(&go_base, &mk_lib("go", "gopkg.in/yaml.v3", None, false))
                .unwrap()
                .as_str(),
            "https://pkg.go.dev/gopkg.in/yaml.v3"
        );

        for seg in ["", ".", ".."] {
            assert!(build_registry_url(&crates_base, &[seg]).is_err());
        }
        assert!(crates_io_urls(&crates_base, &mk_lib("cargo", "../evil", None, false)).is_err());
        assert!(pypi_urls(&pypi_base, &mk_lib("pypi", "requests?x=1", None, false)).is_err());
        assert!(npm_packument_url(&npm_base, &mk_lib("npm", "@scope/..", None, false)).is_err());
        assert!(go_docs_url(&go_base, &mk_lib("go", "github.com/../evil", None, false)).is_err());
    }

    #[test]
    fn resolvers_reject_crafted_names_and_versions_without_hitting_registry() {
        let ok_body = r#"{"version":{"documentation":"https://docs.example.test/ok"},"crate":{"documentation":"https://docs.example.test/ok"},"info":{"docs_url":"https://docs.example.test/ok"},"homepage":"https://docs.example.test/ok"}"#;
        let (port, logged) = mock_registry(vec![], Some(ok_body));
        let base_url = Url::parse(&format!("http://127.0.0.1:{port}")).unwrap();
        let agent = registry::http_agent(true);

        for lib in [
            mk_lib("cargo", "../evil", None, false),
            mk_lib("cargo", ".", None, false),
            mk_lib("cargo", "..", None, false),
            mk_lib("cargo", "foo/bar", None, false),
            mk_lib("cargo", "serde?x=1", None, false),
            mk_lib("cargo", "serde#frag", None, false),
            mk_lib("cargo", "serde%2f", None, false),
            mk_lib("cargo", "serde\\x", None, false),
            mk_lib("cargo", "serde bad", None, false),
            mk_lib("cargo", "serde\u{0007}", None, false),
            mk_lib("cargo", "serde\n", None, false),
            mk_lib("cargo", "serde", Some("1.0.0/../evil"), true),
            mk_lib("cargo", "serde", Some("1.0.0?x=1"), true),
            mk_lib("cargo", "serde", Some("1.0.0#frag"), true),
            mk_lib("cargo", "serde", Some("1.0.0\n"), true),
        ] {
            assert!(
                resolve_crates_io(&agent, &base_url, true, &lib).is_err(),
                "cargo lib should be rejected: {lib:?}"
            );
        }

        for lib in [
            mk_lib("pypi", "../evil", None, false),
            mk_lib("pypi", ".", None, false),
            mk_lib("pypi", "..", None, false),
            mk_lib("pypi", "requests/../../evil", None, false),
            mk_lib("pypi", "requests?x=1", None, false),
            mk_lib("pypi", "requests#frag", None, false),
            mk_lib("pypi", "requests%2f", None, false),
            mk_lib("pypi", "requests\\x", None, false),
            mk_lib("pypi", "requests bad", None, false),
            mk_lib("pypi", "requests\u{0007}", None, false),
            mk_lib("pypi", "requests\n", None, false),
            mk_lib("pypi", "requests", Some("2.31.0/../evil"), true),
            mk_lib("pypi", "requests", Some("2.31.0?x=1"), true),
            mk_lib("pypi", "requests", Some("2.31.0\n"), true),
        ] {
            assert!(
                resolve_pypi(&agent, &base_url, true, &lib).is_err(),
                "pypi lib should be rejected: {lib:?}"
            );
        }

        for lib in [
            mk_lib("npm", "../evil", None, false),
            mk_lib("npm", ".", None, false),
            mk_lib("npm", "..", None, false),
            mk_lib("npm", "foo/bar", None, false),
            mk_lib("npm", "@/pkg", None, false),
            mk_lib("npm", "@scope/", None, false),
            mk_lib("npm", "@scope/pkg/extra", None, false),
            mk_lib("npm", "@../pkg", None, false),
            mk_lib("npm", "@scope/..", None, false),
            mk_lib("npm", "express?x=1", None, false),
            mk_lib("npm", "express#frag", None, false),
            mk_lib("npm", "express%2f", None, false),
            mk_lib("npm", "express\\x", None, false),
            mk_lib("npm", "express bad", None, false),
            mk_lib("npm", "express\u{0007}", None, false),
            mk_lib("npm", "express\n", None, false),
            mk_lib("npm", "@types/node", Some("20.0.0/../evil"), true),
            mk_lib("npm", "@types/node", Some("20.0.0?x=1"), true),
            mk_lib("npm", "@types/node", Some("20.0.0\n"), true),
        ] {
            assert!(
                resolve_npm(&agent, &base_url, true, &lib).is_err(),
                "npm lib should be rejected: {lib:?}"
            );
        }

        for lib in [
            mk_lib("go", "github.com/../evil", None, false),
            mk_lib("go", "github.com/./evil", None, false),
            mk_lib("go", "github.com//evil", None, false),
            mk_lib("go", "github.com/a/b?x=1", None, false),
            mk_lib("go", "github.com/a/b#frag", None, false),
            mk_lib("go", "github.com/a/b%2f", None, false),
            mk_lib("go", "github.com/a\\b", None, false),
            mk_lib("go", "github.com/a b", None, false),
            mk_lib("go", "github.com/a\u{0007}b", None, false),
            mk_lib(
                "go",
                "github.com/gin-gonic/gin",
                Some("v1.9.1/../evil"),
                true,
            ),
            mk_lib("go", "github.com/gin-gonic/gin", Some("v1.9.1?x=1"), true),
            mk_lib("go", "github.com/gin-gonic/gin", Some("v1.9.1#frag"), true),
        ] {
            assert!(
                registry::resolve_library_docs(&agent, &lib, None).is_err(),
                "go lib should be rejected: {lib:?}"
            );
        }

        let requests = logged.lock().unwrap();
        assert!(
            requests.is_empty(),
            "crafted inputs must never hit registry, got: {requests:?}"
        );
    }

    #[test]
    fn pypi_cache_keys_normalize_pep503_and_reuse_legacy_corpus() {
        let typing_under = mk_lib("pypi", "typing_extensions", None, false);
        let typing_dash = mk_lib("pypi", "typing-extensions", None, false);
        assert_eq!(cache_key(&typing_under).0, "typing-extensions-pypi");
        assert_eq!(cache_key(&typing_under), cache_key(&typing_dash));
        assert_eq!(
            cache_key(&mk_lib("pypi", "foo.bar", None, false)).0,
            "foo-bar-pypi"
        );
        assert_eq!(
            cache_key(&mk_lib("pypi", "a__.-b", None, false)).0,
            "a-b-pypi"
        );
        assert_eq!(
            cache_key(&mk_lib("pypi", "Foo__Bar", None, false)).0,
            "foo-bar-pypi"
        );

        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        put_corpus(state, "typing_extensions-pypi", "latest");
        assert_eq!(
            cached_key(state, &typing_under, std::slice::from_ref(&typing_under))
                .unwrap()
                .unwrap()
                .0,
            "typing_extensions-pypi"
        );

        put_corpus(state, "typing-extensions-pypi", "latest");
        assert_eq!(
            cached_key(state, &typing_under, std::slice::from_ref(&typing_under))
                .unwrap()
                .unwrap()
                .0,
            "typing-extensions-pypi"
        );
    }

    #[test]
    fn resolve_npm_uses_version_then_latest_then_packument_for_scoped_and_unscoped() {
        let types_node_packument = r#"{
            "homepage": "https://fallback.example/node",
            "dist-tags": {"latest": "22.0.0"},
            "versions": {
                "20.11.0": {"homepage": "https://docs.example/types-node-20"},
                "22.0.0": {"homepage": "https://docs.example/types-node-latest"},
                "18.0.0": {}
            }
        }"#;
        let aws_packument = r#"{
            "homepage": "https://docs.example/aws-packument",
            "dist-tags": {"latest": "3.500.0"},
            "versions": {"3.500.0": {}}
        }"#;
        let unscoped_packument = r#"{
            "homepage": "https://docs.example/unscoped-packument",
            "dist-tags": {"latest": "1.2.0"},
            "versions": {"1.2.0": {}}
        }"#;
        let (port, logged) = mock_registry(
            vec![
                (
                    "/@types%2Fnode/20.11.0",
                    r#"{"homepage": "https://docs.example/types-node-20"}"#,
                ),
                (
                    "/@types%2Fnode/latest",
                    r#"{"homepage": "https://docs.example/types-node-latest"}"#,
                ),
                ("/@types%2Fnode", types_node_packument),
                ("/@aws-sdk%2Fclient-s3", aws_packument),
                ("/unscoped-pkg", unscoped_packument),
            ],
            None,
        );
        let base_url = Url::parse(&format!("http://127.0.0.1:{port}")).unwrap();
        let agent = registry::http_agent(true);

        // Exact version hits `/<name>/<version>` directly for scoped npm.
        assert_eq!(
            resolve_npm(
                &agent,
                &base_url,
                true,
                &mk_lib("npm", "@types/node", Some("20.11.0"), true)
            )
            .unwrap(),
            "https://docs.example/types-node-20"
        );
        // Missing version falls back to `/latest`.
        assert_eq!(
            resolve_npm(
                &agent,
                &base_url,
                true,
                &mk_lib("npm", "@types/node", Some("18.0.0"), true)
            )
            .unwrap(),
            "https://docs.example/types-node-latest"
        );
        // Non-exact version skips `/<version>` and goes straight to `/latest`.
        assert_eq!(
            resolve_npm(
                &agent,
                &base_url,
                true,
                &mk_lib("npm", "@types/node", Some("^20.0.0"), false)
            )
            .unwrap(),
            "https://docs.example/types-node-latest"
        );
        // Large scoped npm falls back version -> latest -> full packument.
        assert_eq!(
            resolve_npm(
                &agent,
                &base_url,
                true,
                &mk_lib("npm", "@aws-sdk/client-s3", Some("3.499.0"), true)
            )
            .unwrap(),
            "https://docs.example/aws-packument"
        );
        // Unscoped npm follows the exact same version -> latest -> full packument order.
        assert_eq!(
            resolve_npm(
                &agent,
                &base_url,
                true,
                &mk_lib("npm", "unscoped-pkg", Some("1.1.0"), true)
            )
            .unwrap(),
            "https://docs.example/unscoped-packument"
        );

        let requests = logged.lock().unwrap();
        assert_eq!(
            *requests,
            vec![
                "/@types%2Fnode/20.11.0",
                "/@types%2Fnode/18.0.0",
                "/@types%2Fnode/latest",
                "/@types%2Fnode/latest",
                "/@aws-sdk%2Fclient-s3/3.499.0",
                "/@aws-sdk%2Fclient-s3/latest",
                "/@aws-sdk%2Fclient-s3",
                "/unscoped-pkg/1.1.0",
                "/unscoped-pkg/latest",
                "/unscoped-pkg",
            ]
        );
    }

    #[test]
    fn corrupt_auto_json_fails_closed_without_overwriting() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let proj = t.path().join("proj");
        std::fs::create_dir_all(state.join("docs")).unwrap();
        std::fs::create_dir_all(&proj).unwrap();
        let raw = "{not valid json";
        std::fs::write(store_path(&state), raw).unwrap();

        let err = run(
            &state,
            Some(&proj.to_string_lossy()),
            false,
            true,
            &Add {
                url: None,
                from: None,
                site: None,
                version: None,
                max_pages: 1000,
                models: &[],
                no_embed: false,
                force: false,
            },
        )
        .unwrap_err();
        assert!(!err.to_string().is_empty());
        assert_eq!(std::fs::read_to_string(store_path(&state)).unwrap(), raw);
    }

    #[test]
    fn corrupt_auto_json_with_no_false_fails_before_hitting_registry() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let proj = t.path().join("proj");
        std::fs::create_dir_all(state.join("docs")).unwrap();
        setup_npm_project(&proj, "demo-pkg");
        let raw = "{not valid json";
        std::fs::write(store_path(&state), raw).unwrap();

        let packument = r#"{
            "dist-tags": {"latest": "1.0.0"},
            "versions": {"1.0.0": {"homepage": "https://docs-host.example/demo"}}
        }"#;
        let (reg_port, reg_logged) = mock_registry(vec![("/demo-pkg", packument)], None);
        let reg_url = format!("http://127.0.0.1:{reg_port}");

        for yes in [false, true] {
            let err = run_with(
                &state,
                Some(&proj.to_string_lossy()),
                yes,
                false,
                &default_add(),
                Some(&reg_url),
            )
            .unwrap_err();
            assert!(!err.to_string().is_empty());
        }
        assert!(
            reg_logged.lock().unwrap().is_empty(),
            "corrupt auto.json must not fire registry requests, got: {:?}",
            *reg_logged.lock().unwrap()
        );
        assert_eq!(std::fs::read_to_string(store_path(&state)).unwrap(), raw);
    }

    #[cfg(windows)]
    #[test]
    fn windows_case_insensitive_key_lookup() {
        let k1 = key_for(Path::new(r"D:\Repo\App"));
        let k2 = key_for(Path::new(r"d:\repo\app"));
        assert_eq!(k1, k2);

        let mut store = Store::default();
        let previous = r"D:\Répertoire\Équipe";
        store.projects.insert(
            previous.into(),
            ProjectState {
                root: previous.into(),
                name: "Équipe".into(),
                consent: Some(false),
                libraries: Vec::new(),
                hosts: Vec::new(),
                pending_hosts: Vec::new(),
                updated_unix: 0,
                last_run: None,
            },
        );
        let key = previous.to_lowercase();
        fold_project_key(&mut store, &key);
        assert_eq!(store.projects[&key].consent, Some(false));
        assert_eq!(store.projects.len(), 1);
    }

    fn setup_npm_project(dir: &Path, pkg_name: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join("package.json"),
            format!(r#"{{"name":"app","dependencies":{{"{pkg_name}":"1.0.0"}}}}"#),
        )
        .unwrap();
    }

    fn default_add() -> Add<'static> {
        Add {
            url: None,
            from: None,
            site: None,
            version: None,
            max_pages: 1000,
            models: &[],
            no_embed: true,
            force: false,
        }
    }

    #[test]
    fn preview_lists_resolved_docs_host_for_uncached_library() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let proj = t.path().join("proj");
        setup_npm_project(&proj, "demo-pkg");

        let packument = r#"{
            "dist-tags": {"latest": "1.0.0"},
            "versions": {"1.0.0": {"homepage": "https://docs-host.example/demo"}}
        }"#;
        let (port, _logged) = mock_registry(vec![("/demo-pkg", packument)], None);
        let reg_url = format!("http://127.0.0.1:{port}");

        let out = run_with(
            &state,
            Some(&proj.to_string_lossy()),
            false,
            false,
            &default_add(),
            Some(&reg_url),
        )
        .unwrap();

        let hosts = out["pending_hosts"].as_array().unwrap();
        assert!(
            hosts
                .iter()
                .any(|h| h.as_str() == Some("docs-host.example")),
            "preview hosts must include resolved docs host, got: {hosts:?}"
        );
        assert_eq!(out["libraries"][0]["docs_host"], "docs-host.example");
    }

    #[test]
    fn sync_approved_skips_unapproved_host_and_crawls_after_approval() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let proj = t.path().join("proj");
        setup_npm_project(&proj, "demo-pkg");

        let (doc_port, doc_logged) = mock_registry(
            vec![(
                "/docs",
                "<html><body><h1>Demo Docs</h1><p>Hello world documentation.</p></body></html>",
            )],
            None,
        );
        // Use "localhost" as the docs host while registry is "127.0.0.1" so they have distinct hostnames.
        let packument: &'static str = Box::leak(
            format!(
                r#"{{"dist-tags":{{"latest":"1.0.0"}},"versions":{{"1.0.0":{{"homepage":"http://localhost:{doc_port}/docs"}}}}}}"#
            )
            .into_boxed_str(),
        );
        let (reg_port, _reg_logged) = mock_registry(vec![("/demo-pkg", packument)], None);
        let reg_url = format!("http://127.0.0.1:{reg_port}");

        // Pre-approve only the registry host (with port), NOT localhost (docs host).
        let root = crate::app::canonical(&proj).unwrap();
        let key = key_for(&root);
        let mut store = Store::default();
        store.projects.insert(
            key.clone(),
            ProjectState {
                root: key.clone(),
                name: "proj".into(),
                consent: Some(true),
                libraries: Vec::new(),
                hosts: vec![format!("127.0.0.1:{reg_port}")],
                pending_hosts: Vec::new(),
                updated_unix: 0,
                last_run: None,
            },
        );
        save_store(&state, &store).unwrap();

        let libs = stack::detected_libs(&root).unwrap();
        let skipped_out =
            sync_approved_with(&state, &root, &libs, &default_add(), None, Some(&reg_url)).unwrap();
        assert!(
            doc_logged.lock().unwrap().is_empty(),
            "unapproved host must not be crawled"
        );
        let skipped = skipped_out["skipped"].as_array().unwrap();
        assert_eq!(skipped.len(), 1, "expected 1 skipped lib: {skipped_out:?}");
        assert!(
            skipped[0]["reason"]
                .as_str()
                .unwrap_or("")
                .contains("not in approved"),
            "expected clear unapproved-host reason, got: {:?}",
            skipped[0]
        );

        // Now approve via `run_with(..., yes=true, ...)` and verify it crawls.
        let approved_out = run_with(
            &state,
            Some(&proj.to_string_lossy()),
            true,
            false,
            &default_add(),
            Some(&reg_url),
        )
        .unwrap();

        assert!(
            !doc_logged.lock().unwrap().is_empty(),
            "approved host must be crawled on subsequent run: {approved_out:?}"
        );
        assert_eq!(approved_out["skipped"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn preview_stays_offline_when_crawler_disabled_or_declined() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let proj = t.path().join("proj");
        setup_npm_project(&proj, "demo-pkg");

        let packument = r#"{
            "dist-tags": {"latest": "1.0.0"},
            "versions": {"1.0.0": {"homepage": "https://docs-host.example/demo"}}
        }"#;
        let (reg_port, reg_logged) = mock_registry(vec![("/demo-pkg", packument)], None);
        let reg_url = format!("http://127.0.0.1:{reg_port}");

        footnote_core::config::set(&state, "library.crawler_enabled", "false").unwrap();
        let disabled_out = run_with(
            &state,
            Some(&proj.to_string_lossy()),
            false,
            false,
            &default_add(),
            Some(&reg_url),
        )
        .unwrap();
        assert_eq!(disabled_out["crawler_enabled"], false);
        assert!(
            reg_logged.lock().unwrap().is_empty(),
            "disabled crawler must not query registries: {:?}",
            *reg_logged.lock().unwrap()
        );

        footnote_core::config::set(&state, "library.crawler_enabled", "true").unwrap();
        run_with(
            &state,
            Some(&proj.to_string_lossy()),
            false,
            true,
            &default_add(),
            Some(&reg_url),
        )
        .unwrap();
        let declined_out = run_with(
            &state,
            Some(&proj.to_string_lossy()),
            false,
            false,
            &default_add(),
            Some(&reg_url),
        )
        .unwrap();
        assert_eq!(declined_out["status"], "no");
        assert!(
            reg_logged.lock().unwrap().is_empty(),
            "declined project preview must stay offline: {:?}",
            *reg_logged.lock().unwrap()
        );
    }

    #[test]
    fn sync_approved_skips_unapproved_registry_host_without_network() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let proj = t.path().join("proj");
        setup_npm_project(&proj, "demo-pkg");

        let packument = r#"{
            "dist-tags": {"latest": "1.0.0"},
            "versions": {"1.0.0": {"homepage": "https://docs-host.example/demo"}}
        }"#;
        let (reg_port, reg_logged) = mock_registry(vec![("/demo-pkg", packument)], None);
        let reg_url = format!("http://127.0.0.1:{reg_port}");

        let root = crate::app::canonical(&proj).unwrap();
        let key = key_for(&root);
        let mut store = Store::default();
        store.projects.insert(
            key.clone(),
            ProjectState {
                root: key.clone(),
                name: "proj".into(),
                consent: Some(true),
                libraries: Vec::new(),
                hosts: vec!["crates.io".into(), "docs.rs".into()],
                pending_hosts: Vec::new(),
                updated_unix: 0,
                last_run: None,
            },
        );
        save_store(&state, &store).unwrap();

        let libs = stack::detected_libs(&root).unwrap();
        let out =
            sync_approved_with(&state, &root, &libs, &default_add(), None, Some(&reg_url)).unwrap();
        assert!(
            reg_logged.lock().unwrap().is_empty(),
            "unapproved registry host must not be contacted: {:?}",
            *reg_logged.lock().unwrap()
        );
        let skipped = out["skipped"].as_array().unwrap();
        assert_eq!(skipped.len(), 1, "expected 1 skipped lib: {out:?}");
        assert!(
            skipped[0]["reason"]
                .as_str()
                .unwrap_or("")
                .contains("not in approved"),
            "expected clear unapproved-host reason, got: {:?}",
            skipped[0]
        );
    }

    #[test]
    fn run_yes_resolves_uncached_library_once() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let proj = t.path().join("proj");
        setup_npm_project(&proj, "demo-pkg");

        let (doc_port, _doc_logged) = mock_registry(
            vec![(
                "/docs",
                "<html><body><h1>Demo Docs</h1><p>Hello world documentation for demo package.</p></body></html>",
            )],
            None,
        );
        let packument: &'static str = Box::leak(
            format!(
                r#"{{"dist-tags":{{"latest":"1.0.0"}},"versions":{{"1.0.0":{{"homepage":"http://127.0.0.1:{doc_port}/docs"}}}}}}"#
            )
            .into_boxed_str(),
        );
        let (reg_port, reg_logged) = mock_registry(vec![("/demo-pkg", packument)], None);
        let reg_url = format!("http://127.0.0.1:{reg_port}");

        let out = run_with(
            &state,
            Some(&proj.to_string_lossy()),
            true,
            false,
            &default_add(),
            Some(&reg_url),
        )
        .unwrap();
        assert_eq!(out["status"], "up_to_date", "{out:?}");
        assert_eq!(out["pending_hosts"].as_array().unwrap().len(), 1);
        let packument_hits = reg_logged
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.as_str() == "/demo-pkg")
            .count();
        assert_eq!(
            packument_hits, 1,
            "uncached library must be resolved once during `docs auto --yes`, got {packument_hits} packument requests"
        );
    }

    #[test]
    fn sync_approved_does_not_overwrite_concurrent_no_consent() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let proj = t.path().join("proj");
        setup_npm_project(&proj, "demo-pkg");

        // Slow docs server so `docs auto --no` runs while `sync_approved` is crawling.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let doc_port = listener.local_addr().unwrap().port();
        let (tx_started, rx_started) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            let mut signalled = false;
            for mut stream in listener.incoming().flatten() {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                if !signalled {
                    signalled = true;
                    let _ = tx_started.send(());
                    std::thread::sleep(std::time::Duration::from_millis(250));
                }
                let body =
                    "<html><body><h1>Demo</h1><p>Content for slow crawl test.</p></body></html>";
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(reply.as_bytes());
            }
        });

        let packument: &'static str = Box::leak(
            format!(
                r#"{{"dist-tags":{{"latest":"1.0.0"}},"versions":{{"1.0.0":{{"homepage":"http://127.0.0.1:{doc_port}/docs"}}}}}}"#
            )
            .into_boxed_str(),
        );
        let (reg_port, _) = mock_registry(vec![("/demo-pkg", packument)], None);
        let reg_url = format!("http://127.0.0.1:{reg_port}");

        let root = crate::app::canonical(&proj).unwrap();
        let key = key_for(&root);
        let mut store = Store::default();
        store.projects.insert(
            key.clone(),
            ProjectState {
                root: key.clone(),
                name: "proj".into(),
                consent: Some(true),
                libraries: Vec::new(),
                hosts: vec![
                    format!("127.0.0.1:{reg_port}"),
                    format!("127.0.0.1:{doc_port}"),
                ],
                pending_hosts: Vec::new(),
                updated_unix: 0,
                last_run: None,
            },
        );
        save_store(&state, &store).unwrap();

        let state_bg = state.clone();
        let proj_str = proj.to_string_lossy().into_owned();
        let reg_url_bg = reg_url.clone();
        let no_handle = std::thread::spawn(move || {
            rx_started.recv().unwrap();
            run_with(
                &state_bg,
                Some(&proj_str),
                false,
                true,
                &default_add(),
                Some(&reg_url_bg),
            )
            .unwrap()
        });

        let libs = stack::detected_libs(&root).unwrap();
        let _ =
            sync_approved_with(&state, &root, &libs, &default_add(), None, Some(&reg_url)).unwrap();
        no_handle.join().unwrap();

        let final_store = load_store_strict(&state).unwrap();
        assert_eq!(
            final_store.projects.get(&key).and_then(|p| p.consent),
            Some(false),
            "concurrent `docs auto --no` consent=false must not be overwritten by sync_approved"
        );
    }
}
