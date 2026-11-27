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

fn load_store(state: &Path) -> Store {
    let path = store_path(state);
    std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn save_store(state: &Path, store: &Store) -> Result<()> {
    let path = store_path(state);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec_pretty(store)?)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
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
    abs.to_string_lossy().into_owned()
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

    let mut store = load_store(state);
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
        let mut store = load_store(state);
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
        let mut store = load_store(state);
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
    let existing = store.projects.get(&key);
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
        for (l, site, version) in uncached {
            match resolve_library_docs(&agent, l) {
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

    let mut store = load_store(state);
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

fn http_agent(allow_loopback: bool) -> ureq::Agent {
    footnote_library::crawl::pinned_agent_with_loopback(
        Duration::from_secs(10),
        "footnote/0.9 (+https://github.com/bobcat88/footnote)",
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
    url: &str,
    base: &Url,
    allow_loopback: bool,
) -> std::result::Result<Option<Value>, String> {
    let parsed = Url::parse(url).map_err(|e| format!("invalid registry URL {url}: {e}"))?;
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
        &parsed,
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
    let base = registry_base(&lib.eco);
    let base_url = Url::parse(&base).map_err(|e| format!("invalid registry URL {base}: {e}"))?;
    let allow_loopback = registry_allows_loopback(&lib.eco, &base_url);
    let resolved = match lib.eco.as_str() {
        "cargo" => resolve_crates_io(agent, &base, &base_url, allow_loopback, lib)?,
        "pypi" => resolve_pypi(agent, &base, &base_url, allow_loopback, lib)?,
        "npm" => resolve_npm(agent, &base, &base_url, allow_loopback, lib)?,
        "go" => match lib.version.as_deref() {
            Some(v) if lib.exact && !v.is_empty() => format!("{base}/{}@{v}", lib.name),
            _ => format!("{base}/{}", lib.name),
        },
        other => return Err(format!("unsupported ecosystem `{other}`")),
    };
    validate_resolved_docs_url(resolved, allow_loopback)
}

fn resolve_crates_io(
    agent: &ureq::Agent,
    base: &str,
    base_url: &Url,
    allow_loopback: bool,
    lib: &Lib,
) -> std::result::Result<String, String> {
    if lib.exact
        && let Some(v) = lib.version.as_deref().filter(|v| !v.is_empty())
        && let Some(json) = get_json(
            agent,
            &format!("{base}/api/v1/crates/{}/{v}", lib.name),
            base_url,
            allow_loopback,
        )?
        && let Some(u) = valid_http_url(json["version"]["documentation"].as_str())
            .or_else(|| valid_http_url(json["version"]["homepage"].as_str()))
    {
        return Ok(u);
    }
    let Some(json) = get_json(
        agent,
        &format!("{base}/api/v1/crates/{}", lib.name),
        base_url,
        allow_loopback,
    )?
    else {
        return Err(format!("crate `{}` not found on crates.io", lib.name));
    };
    valid_http_url(json["crate"]["documentation"].as_str())
        .or_else(|| valid_http_url(json["crate"]["homepage"].as_str()))
        .ok_or_else(|| "no documentation URL in crates.io metadata".to_string())
}

fn resolve_pypi(
    agent: &ureq::Agent,
    base: &str,
    base_url: &Url,
    allow_loopback: bool,
    lib: &Lib,
) -> std::result::Result<String, String> {
    let json = if lib.exact
        && let Some(v) = lib.version.as_deref().filter(|v| !v.is_empty())
    {
        match get_json(
            agent,
            &format!("{base}/pypi/{}/{v}/json", lib.name),
            base_url,
            allow_loopback,
        )? {
            Some(j) => Some(j),
            None => get_json(
                agent,
                &format!("{base}/pypi/{}/json", lib.name),
                base_url,
                allow_loopback,
            )?,
        }
    } else {
        get_json(
            agent,
            &format!("{base}/pypi/{}/json", lib.name),
            base_url,
            allow_loopback,
        )?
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
    base: &str,
    base_url: &Url,
    allow_loopback: bool,
    lib: &Lib,
) -> std::result::Result<String, String> {
    let exact_version = lib
        .exact
        .then_some(lib.version.as_deref())
        .flatten()
        .filter(|v| !v.is_empty());
    if let Some(v) = exact_version
        && let Some(json) = get_json(
            agent,
            &format!("{base}/{}/{v}", lib.name),
            base_url,
            allow_loopback,
        )?
        && let Some(u) = valid_http_url(json["homepage"].as_str())
    {
        return Ok(u);
    }
    if let Some(json) = get_json(
        agent,
        &format!("{base}/{}/latest", lib.name),
        base_url,
        allow_loopback,
    )? && let Some(u) = valid_http_url(json["homepage"].as_str())
    {
        return Ok(u);
    }
    let Some(json) = get_json(
        agent,
        &format!("{base}/{}", lib.name),
        base_url,
        allow_loopback,
    )?
    else {
        return Err(format!("package `{}` not found on npm", lib.name));
    };
    if let Some(v) = exact_version
        && let Some(u) = valid_http_url(json["versions"][v]["homepage"].as_str())
    {
        return Ok(u);
    }
    valid_http_url(json["homepage"].as_str())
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
            &format!("http://127.0.0.1:{port}/api/v1/crates/serde"),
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
}
