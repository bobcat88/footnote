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
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use url::Url;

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
    #[serde(default)]
    updated_unix: u64,
    #[serde(default)]
    last_run: Option<Value>,
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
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

fn registry_base(eco: &str) -> String {
    let (env_var, default) = match eco {
        "cargo" => ("FOOTNOTE_CRATES_IO_URL", "https://crates.io"),
        "pypi" => ("FOOTNOTE_PYPI_URL", "https://pypi.org"),
        "npm" => ("FOOTNOTE_NPM_URL", "https://registry.npmjs.org"),
        "go" => ("FOOTNOTE_GO_DOCS_URL", "https://pkg.go.dev"),
        _ => return String::new(),
    };
    std::env::var(env_var)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| default.to_string())
        .trim_end_matches('/')
        .to_string()
}

fn host_of(raw_url: &str) -> Option<String> {
    Url::parse(raw_url).ok().and_then(|u| {
        u.host_str().map(|h| match u.port() {
            Some(p) => format!("{h}:{p}"),
            None => h.to_string(),
        })
    })
}

/// Offline: compute the registry/docs hosts that would be contacted for `libs`.
fn hosts_for_libs(libs: &[Lib]) -> Vec<String> {
    let mut hosts = BTreeSet::new();
    for l in libs {
        let base = registry_base(&l.eco);
        if let Some(h) = host_of(&base) {
            hosts.insert(h);
        }
        if l.eco == "cargo" && std::env::var_os("FOOTNOTE_CRATES_IO_URL").is_none() {
            hosts.insert("docs.rs".to_string());
        }
    }
    hosts.into_iter().collect()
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

fn cache_key(l: &Lib) -> (String, String) {
    let site = docs::safe("site", &l.name).unwrap_or_else(|_| l.name.clone());
    let version = match l.version.as_deref() {
        Some(v) if l.exact && !v.is_empty() => {
            docs::safe("version", v).unwrap_or_else(|_| "latest".into())
        }
        _ => "latest".to_string(),
    };
    (site, version)
}

fn status_str(consent: Option<bool>) -> &'static str {
    match consent {
        None => "pending",
        Some(true) => "yes",
        Some(false) => "no",
    }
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

    let mut store = load_store_strict(state)?;
    fold_project_key(&mut store, &key);
    let existing_consent = store.projects.get(&key).and_then(|p| p.consent);

    match existing_consent {
        None => {
            store.projects.insert(
                key.clone(),
                ProjectState {
                    root: key.clone(),
                    name: project_name(&root),
                    consent: None,
                    libraries: lib_values.clone(),
                    hosts: hosts.clone(),
                    updated_unix: now_unix(),
                    last_run: None,
                },
            );
            save_store(state, &store)?;
            Ok(json!({
                "status": "ask",
                "project": key,
                "name": project_name(&root),
                "count": libs.len(),
                "prompt": format!("Fetch docs for {} {}?", libs.len(), if libs.len() == 1 { "library" } else { "libraries" }),
                "libraries": lib_values,
                "hosts": hosts,
                "next": format!("footnote docs auto --yes {}", key),
            }))
        }
        Some(false) => {
            if let Some(entry) = store.projects.get_mut(&key) {
                entry.libraries = lib_values;
                entry.hosts = hosts;
                entry.updated_unix = now_unix();
                save_store(state, &store)?;
            }
            Ok(json!({"status": "declined", "project": key}))
        }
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
    let hosts = hosts_for_libs(&libs);
    let lib_values: Vec<Value> = libs.iter().map(lib_json).collect();

    if no {
        let mut store = load_store_strict(state)?;
        fold_project_key(&mut store, &key);
        store.projects.insert(
            key.clone(),
            ProjectState {
                root: key.clone(),
                name: project_name(&root),
                consent: Some(false),
                libraries: lib_values.clone(),
                hosts: hosts.clone(),
                updated_unix: now_unix(),
                last_run: store.projects.get(&key).and_then(|p| p.last_run.clone()),
            },
        );
        save_store(state, &store)?;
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

    if yes {
        let mut store = load_store_strict(state)?;
        fold_project_key(&mut store, &key);
        store.projects.insert(
            key.clone(),
            ProjectState {
                root: key.clone(),
                name: project_name(&root),
                consent: Some(true),
                libraries: lib_values,
                hosts,
                updated_unix: now_unix(),
                last_run: store.projects.get(&key).and_then(|p| p.last_run.clone()),
            },
        );
        save_store(state, &store)?;
        return sync_approved(state, &root, &libs, a);
    }

    // Status / preview for one project without network calls.
    let store = load_store(state);
    let existing = store.projects.get(&key).or_else(|| {
        #[cfg(windows)]
        {
            legacy_project_key(&store, &key).and_then(|old| store.projects.get(old))
        }
        #[cfg(not(windows))]
        {
            None
        }
    });
    let consent = existing.and_then(|p| p.consent);
    Ok(json!({
        "status": status_str(consent),
        "enabled": enabled,
        "crawler_enabled": crawler_enabled,
        "project": key,
        "name": project_name(&root),
        "count": libs.len(),
        "prompt": format!("Fetch docs for {} {}?", libs.len(), if libs.len() == 1 { "library" } else { "libraries" }),
        "libraries": lib_values,
        "hosts": hosts,
        "last_run": existing.and_then(|p| p.last_run.clone()),
    }))
}

fn sync_approved(state: &Path, root: &Path, libs: &[Lib], a: &Add) -> Result<Value> {
    let key = key_for(root);
    let hosts = hosts_for_libs(libs);
    let lib_values: Vec<Value> = libs.iter().map(lib_json).collect();

    let mut cached = Vec::new();
    let mut uncached = Vec::new();
    for l in libs {
        let (site, version) = cache_key(l);
        if docs::is_cached(state, &site, &version)? {
            cached.push(json!({
                "name": l.name,
                "ecosystem": l.eco,
                "site": site,
                "version": version,
            }));
        } else {
            uncached.push((l, site, version));
        }
    }

    let mut skipped = Vec::new();
    let mut resolved: Vec<(String, String, String, String)> = Vec::new();
    if !uncached.is_empty() {
        let agent = http_agent(false);
        let outcomes = resolve_all(&agent, uncached.iter().map(|(l, _, _)| *l).collect());
        for ((l, site, version), outcome) in uncached.into_iter().zip(outcomes) {
            match outcome {
                Ok(url) => resolved.push((url, site, version, l.name.clone())),
                Err(reason) => skipped.push(json!({
                    "name": l.name,
                    "ecosystem": l.eco,
                    "version": l.version,
                    "reason": reason,
                })),
            }
        }
    }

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

    let mut store = load_store_strict(state)?;
    fold_project_key(&mut store, &key);
    store.projects.insert(
        key.clone(),
        ProjectState {
            root: key.clone(),
            name: project_name(root),
            consent: Some(true),
            libraries: lib_values,
            hosts,
            updated_unix: now_unix(),
            last_run: Some(last_run.clone()),
        },
    );
    save_store(state, &store)?;

    Ok(json!({
        "status": status,
        "project": key,
        "name": project_name(root),
        "cached": cached,
        "skipped": skipped,
        "libraries": ingest_report["libraries"],
        "quarantined": total_quarantined,
        "embedding": ingest_report["embedding"],
    }))
}

/// Registry lookups in flight at once: the wait per library is the round trip, but one registry must not be flooded.
const RESOLVE_THREADS: usize = 4;

/// `resolve_library_docs` for every library, a few at a time, results in the order of `libs`.
fn resolve_all(agent: &ureq::Agent, libs: Vec<&Lib>) -> Vec<std::result::Result<String, String>> {
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    let next = AtomicUsize::new(0);
    let out: Mutex<Vec<Option<std::result::Result<String, String>>>> =
        Mutex::new(vec![None; libs.len()]);
    std::thread::scope(|scope| {
        for _ in 0..RESOLVE_THREADS.min(libs.len()) {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(lib) = libs.get(i) else { break };
                    let r = resolve_library_docs(agent, lib);
                    out.lock().unwrap_or_else(|e| e.into_inner())[i] = Some(r);
                }
            });
        }
    });
    out.into_inner()
        .unwrap_or_else(|e| e.into_inner())
        .into_iter()
        .map(|r| r.unwrap_or_else(|| Err("registry lookup did not finish".into())))
        .collect()
}

fn http_agent(allow_loopback: bool) -> ureq::Agent {
    footnote_library::crawl::pinned_agent_with_loopback(
        Duration::from_secs(10),
        "footnote/0.9 (+https://gitlab.com/johanproust/footnote)",
        allow_loopback,
    )
}

fn registry_allows_loopback(eco: &str, base: &Url) -> bool {
    let env_var = match eco {
        "cargo" => "FOOTNOTE_CRATES_IO_URL",
        "pypi" => "FOOTNOTE_PYPI_URL",
        "npm" => "FOOTNOTE_NPM_URL",
        "go" => "FOOTNOTE_GO_DOCS_URL",
        _ => return false,
    };
    std::env::var_os(env_var).is_some() && footnote_library::crawl::is_loopback_url(base)
}

fn get_json(
    agent: &ureq::Agent,
    url: &Url,
    base: &Url,
    allow_loopback: bool,
) -> std::result::Result<Option<Value>, String> {
    let pinned = footnote_library::crawl::pinned_host_for(base).map(|h| vec![h]);
    let loopback_agent;
    let active_agent = if allow_loopback {
        loopback_agent = http_agent(true);
        &loopback_agent
    } else {
        agent
    };
    let (mut res, _) = footnote_library::crawl::get_validated(
        active_agent,
        url,
        allow_loopback,
        pinned.as_deref(),
    )
    .map_err(|e| match e {
        ureq::Error::StatusCode(403) => {
            format!("refused cross-host or unsafe redirect for {url}")
        }
        other => format!("request to {url} failed: {other}"),
    })?;
    let code = res.status().as_u16();
    if code == 404 {
        return Ok(None);
    }
    if code >= 400 {
        return Err(format!("registry returned HTTP {code} for {url}"));
    }
    let body = res
        .body_mut()
        .with_config()
        .limit(2 * 1024 * 1024)
        .read_to_string()
        .map_err(|e| format!("reading response from {url} failed: {e}"))?;
    let v: Value =
        serde_json::from_str(&body).map_err(|e| format!("invalid JSON from {url}: {e}"))?;
    Ok(Some(v))
}

fn build_registry_url(base_url: &Url, segments: &[&str]) -> std::result::Result<Url, String> {
    let mut url = base_url.clone();
    url.set_query(None);
    url.set_fragment(None);
    {
        let mut path = url
            .path_segments_mut()
            .map_err(|_| format!("invalid registry base URL `{base_url}`"))?;
        path.pop_if_empty();
        for &seg in segments {
            if seg.is_empty() || matches!(seg, "." | "..") {
                return Err(format!("invalid registry path segment `{seg}`"));
            }
            path.push(seg);
        }
    }
    Ok(url)
}

fn exact_version(lib: &Lib) -> Option<&str> {
    lib.exact
        .then_some(lib.version.as_deref())
        .flatten()
        .filter(|v| !v.is_empty())
}

fn crates_io_urls(base_url: &Url, lib: &Lib) -> std::result::Result<(Option<Url>, Url), String> {
    if lib.eco != "cargo" {
        return Err(format!("expected cargo ecosystem, got `{}`", lib.eco));
    }
    stack::validate_lib(lib)?;
    let versioned = exact_version(lib)
        .map(|v| build_registry_url(base_url, &["api", "v1", "crates", &lib.name, v]))
        .transpose()?;
    let unversioned = build_registry_url(base_url, &["api", "v1", "crates", &lib.name])?;
    Ok((versioned, unversioned))
}

fn pypi_urls(base_url: &Url, lib: &Lib) -> std::result::Result<(Option<Url>, Url), String> {
    if lib.eco != "pypi" {
        return Err(format!("expected pypi ecosystem, got `{}`", lib.eco));
    }
    stack::validate_lib(lib)?;
    let versioned = exact_version(lib)
        .map(|v| build_registry_url(base_url, &["pypi", &lib.name, v, "json"]))
        .transpose()?;
    let unversioned = build_registry_url(base_url, &["pypi", &lib.name, "json"])?;
    Ok((versioned, unversioned))
}

fn npm_packument_url(base_url: &Url, lib: &Lib) -> std::result::Result<Url, String> {
    if lib.eco != "npm" {
        return Err(format!("expected npm ecosystem, got `{}`", lib.eco));
    }
    stack::validate_lib(lib)?;
    build_registry_url(base_url, &[&lib.name])
}

fn npm_packument_homepage(json: &Value, exact_ver: Option<&str>) -> Option<String> {
    if let Some(v) = exact_ver
        && let Some(u) = valid_http_url(json["versions"][v]["homepage"].as_str())
    {
        return Some(u);
    }
    if let Some(latest) = json["dist-tags"]["latest"].as_str()
        && let Some(u) = valid_http_url(json["versions"][latest]["homepage"].as_str())
    {
        return Some(u);
    }
    valid_http_url(json["homepage"].as_str())
}

fn go_docs_url(base_url: &Url, lib: &Lib) -> std::result::Result<Url, String> {
    if lib.eco != "go" {
        return Err(format!("expected go ecosystem, got `{}`", lib.eco));
    }
    stack::validate_lib(lib)?;
    let mut segments: Vec<String> = lib.name.split('/').map(str::to_string).collect();
    if let Some(v) = exact_version(lib)
        && let Some(last) = segments.last_mut()
    {
        last.push('@');
        last.push_str(v);
    }
    let refs: Vec<&str> = segments.iter().map(String::as_str).collect();
    build_registry_url(base_url, &refs)
}

fn valid_http_url(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    let u = Url::parse(s).ok()?;
    matches!(u.scheme(), "http" | "https").then(|| s.to_string())
}

fn validate_resolved_docs_url(
    raw: String,
    allow_loopback: bool,
) -> std::result::Result<String, String> {
    let parsed = Url::parse(&raw).map_err(|e| format!("invalid documentation URL {raw}: {e}"))?;
    let safe_loopback = allow_loopback && footnote_library::crawl::is_loopback_url(&parsed);
    if !footnote_library::crawl::is_safe_url(&parsed, safe_loopback) {
        return Err(format!("refusing unsafe documentation URL: {raw}"));
    }
    Ok(raw)
}

fn resolve_library_docs(agent: &ureq::Agent, lib: &Lib) -> std::result::Result<String, String> {
    stack::validate_lib(lib)?;
    let base = registry_base(&lib.eco);
    let base_url = Url::parse(&base).map_err(|e| format!("invalid registry URL {base}: {e}"))?;
    let allow_loopback = registry_allows_loopback(&lib.eco, &base_url);
    let resolved = match lib.eco.as_str() {
        "cargo" => resolve_crates_io(agent, &base_url, allow_loopback, lib)?,
        "pypi" => resolve_pypi(agent, &base_url, allow_loopback, lib)?,
        "npm" => resolve_npm(agent, &base_url, allow_loopback, lib)?,
        "go" => go_docs_url(&base_url, lib)?.into(),
        other => return Err(format!("unsupported ecosystem `{other}`")),
    };
    validate_resolved_docs_url(resolved, allow_loopback)
}

fn resolve_crates_io(
    agent: &ureq::Agent,
    base_url: &Url,
    allow_loopback: bool,
    lib: &Lib,
) -> std::result::Result<String, String> {
    let (versioned_url, unversioned_url) = crates_io_urls(base_url, lib)?;
    if let Some(url) = versioned_url
        && let Some(json) = get_json(agent, &url, base_url, allow_loopback)?
        && let Some(u) = valid_http_url(json["version"]["documentation"].as_str())
            .or_else(|| valid_http_url(json["version"]["homepage"].as_str()))
    {
        return Ok(u);
    }
    let Some(json) = get_json(agent, &unversioned_url, base_url, allow_loopback)? else {
        return Err(format!("crate `{}` not found on crates.io", lib.name));
    };
    valid_http_url(json["crate"]["documentation"].as_str())
        .or_else(|| valid_http_url(json["crate"]["homepage"].as_str()))
        .ok_or_else(|| "no documentation URL in crates.io metadata".to_string())
}

fn resolve_pypi(
    agent: &ureq::Agent,
    base_url: &Url,
    allow_loopback: bool,
    lib: &Lib,
) -> std::result::Result<String, String> {
    let (versioned_url, unversioned_url) = pypi_urls(base_url, lib)?;
    let json = if let Some(url) = versioned_url {
        match get_json(agent, &url, base_url, allow_loopback)? {
            Some(j) => Some(j),
            None => get_json(agent, &unversioned_url, base_url, allow_loopback)?,
        }
    } else {
        get_json(agent, &unversioned_url, base_url, allow_loopback)?
    };
    let Some(json) = json else {
        return Err(format!("package `{}` not found on PyPI", lib.name));
    };
    let info = &json["info"];
    if let Some(urls) = info["project_urls"].as_object() {
        for wanted in ["documentation", "docs", "doc", "homepage", "home"] {
            if let Some(u) = urls
                .iter()
                .find(|(k, _)| k.to_ascii_lowercase() == wanted)
                .and_then(|(_, v)| valid_http_url(v.as_str()))
            {
                return Ok(u);
            }
        }
    }
    valid_http_url(info["docs_url"].as_str())
        .or_else(|| valid_http_url(info["home_page"].as_str()))
        .ok_or_else(|| "no documentation URL in PyPI metadata".to_string())
}

fn resolve_npm(
    agent: &ureq::Agent,
    base_url: &Url,
    allow_loopback: bool,
    lib: &Lib,
) -> std::result::Result<String, String> {
    if lib.eco != "npm" {
        return Err(format!("expected npm ecosystem, got `{}`", lib.eco));
    }
    stack::validate_lib(lib)?;
    let exact_ver = exact_version(lib);
    if lib.name.starts_with('@') {
        let packument_url = npm_packument_url(base_url, lib)?;
        let Some(json) = get_json(agent, &packument_url, base_url, allow_loopback)? else {
            return Err(format!("package `{}` not found on npm", lib.name));
        };
        return npm_packument_homepage(&json, exact_ver)
            .ok_or_else(|| "no homepage URL in npm metadata".to_string());
    }
    if let Some(v) = exact_ver {
        let ver_url = build_registry_url(base_url, &[&lib.name, v])?;
        if let Some(json) = get_json(agent, &ver_url, base_url, allow_loopback)?
            && let Some(u) = valid_http_url(json["homepage"].as_str())
        {
            return Ok(u);
        }
    }
    let latest_url = build_registry_url(base_url, &[&lib.name, "latest"])?;
    if let Some(json) = get_json(agent, &latest_url, base_url, allow_loopback)?
        && let Some(u) = valid_http_url(json["homepage"].as_str())
    {
        return Ok(u);
    }
    let packument_url = npm_packument_url(base_url, lib)?;
    let Some(json) = get_json(agent, &packument_url, base_url, allow_loopback)? else {
        return Err(format!("package `{}` not found on npm", lib.name));
    };
    npm_packument_homepage(&json, exact_ver)
        .ok_or_else(|| "no homepage URL in npm metadata".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let agent = http_agent(true);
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
        let got = resolve_all(&http_agent(false), libs.iter().collect());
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
        assert!(resolve_all(&http_agent(false), Vec::new()).is_empty());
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
        let agent = http_agent(true);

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
                resolve_library_docs(&agent, &lib).is_err(),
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
    fn resolve_npm_scoped_packages_use_single_encoded_packument_and_precedence() {
        let types_node_packument = r#"{
            "homepage": "https://fallback.example/node",
            "dist-tags": {"latest": "22.0.0"},
            "versions": {
                "20.11.0": {"homepage": "https://docs.example/types-node-20"},
                "22.0.0": {"homepage": "https://docs.example/types-node-latest"},
                "18.0.0": {}
            }
        }"#;
        let cf_packument = r#"{
            "homepage": "https://docs.example/cf-top",
            "dist-tags": {"latest": "4.0.0"},
            "versions": {"4.0.0": {}}
        }"#;
        let (port, logged) = mock_registry(
            vec![
                ("/@types%2Fnode", types_node_packument),
                ("/@cloudflare%2Fworkers-types", cf_packument),
            ],
            None,
        );
        let base_url = Url::parse(&format!("http://127.0.0.1:{port}")).unwrap();
        let agent = http_agent(true);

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
        assert_eq!(
            resolve_npm(
                &agent,
                &base_url,
                true,
                &mk_lib("npm", "@cloudflare/workers-types", None, false)
            )
            .unwrap(),
            "https://docs.example/cf-top"
        );

        let requests = logged.lock().unwrap();
        assert_eq!(
            *requests,
            vec![
                "/@types%2Fnode",
                "/@types%2Fnode",
                "/@types%2Fnode",
                "/@cloudflare%2Fworkers-types",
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
                updated_unix: 0,
                last_run: None,
            },
        );
        let key = previous.to_lowercase();
        fold_project_key(&mut store, &key);
        assert_eq!(store.projects[&key].consent, Some(false));
        assert_eq!(store.projects.len(), 1);
    }
}
