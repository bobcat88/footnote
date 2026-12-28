//! Ecosystem registry URL construction and documentation resolution.

use crate::stack::{self, Lib};
use serde_json::Value;
use std::time::Duration;
use url::Url;

pub(super) fn registry_base(eco: &str) -> String {
    let Some((env_var, default)) = registry_config(eco) else {
        return String::new();
    };
    std::env::var(env_var)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| default.to_string())
        .trim_end_matches('/')
        .to_string()
}

pub(super) fn registry_base_with(eco: &str, npm_url: Option<&str>) -> String {
    if eco == "npm"
        && let Some(url) = npm_url.filter(|v| !v.trim().is_empty())
    {
        return url.trim_end_matches('/').to_string();
    }
    registry_base(eco)
}

fn registry_config(eco: &str) -> Option<(&'static str, &'static str)> {
    match eco {
        "cargo" => Some(("FOOTNOTE_CRATES_IO_URL", "https://crates.io")),
        "pypi" => Some(("FOOTNOTE_PYPI_URL", "https://pypi.org")),
        "npm" => Some(("FOOTNOTE_NPM_URL", "https://registry.npmjs.org")),
        "go" => Some(("FOOTNOTE_GO_DOCS_URL", "https://pkg.go.dev")),
        _ => None,
    }
}

pub(super) fn host_of(raw_url: &str) -> Option<String> {
    Url::parse(raw_url).ok().and_then(|u| {
        u.host_str().map(|h| {
            let h = h.trim_end_matches('.').to_ascii_lowercase();
            match u.port() {
                Some(p) => format!("{h}:{p}"),
                None => h,
            }
        })
    })
}

/// Registry lookups in flight at once: the wait per library is the round trip, but one registry must not be flooded.
const RESOLVE_THREADS: usize = 4;

/// `resolve_library_docs` for every library, a few at a time, results in the order of `libs`.
pub(super) fn resolve_all(
    agent: &ureq::Agent,
    libs: Vec<&Lib>,
    npm_url: Option<&str>,
) -> Vec<std::result::Result<String, String>> {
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
                    let r = resolve_library_docs(agent, lib, npm_url);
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

pub(super) fn http_agent(allow_loopback: bool) -> ureq::Agent {
    footnote_library::http::pinned_agent_with_loopback(
        Duration::from_secs(10),
        "footnote/0.9 (+https://gitlab.com/johanproust/footnote)",
        allow_loopback,
    )
}

pub(super) fn registry_allows_loopback(eco: &str, base: &Url) -> bool {
    let Some((env_var, _)) = registry_config(eco) else {
        return false;
    };
    std::env::var_os(env_var).is_some() && footnote_library::http::is_loopback_url(base)
}

pub(super) fn get_json(
    agent: &ureq::Agent,
    url: &Url,
    base: &Url,
    allow_loopback: bool,
) -> std::result::Result<Option<Value>, String> {
    let pinned = footnote_library::http::pinned_host_for(base).map(|h| vec![h]);
    let loopback_agent;
    let active_agent = if allow_loopback {
        loopback_agent = http_agent(true);
        &loopback_agent
    } else {
        agent
    };
    let (mut res, _) = if allow_loopback && base.scheme() == "http" {
        footnote_library::http::get_validated(active_agent, url, true, pinned.as_deref())
    } else {
        footnote_library::http::get_validated_https(
            active_agent,
            url,
            allow_loopback,
            pinned.as_deref(),
        )
    }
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
    let body = footnote_library::http::read_text(res.body_mut(), 2 * 1024 * 1024)
        .map_err(|e| format!("reading response from {url} failed: {e}"))?;
    let v: Value =
        serde_json::from_str(&body).map_err(|e| format!("invalid JSON from {url}: {e}"))?;
    Ok(Some(v))
}

pub(super) fn build_registry_url(
    base_url: &Url,
    segments: &[&str],
) -> std::result::Result<Url, String> {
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

pub(super) fn exact_version(lib: &Lib) -> Option<&str> {
    lib.exact
        .then_some(lib.version.as_deref())
        .flatten()
        .filter(|v| !v.is_empty())
}

pub(super) fn crates_io_urls(
    base_url: &Url,
    lib: &Lib,
) -> std::result::Result<(Option<Url>, Url), String> {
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

pub(super) fn pypi_urls(
    base_url: &Url,
    lib: &Lib,
) -> std::result::Result<(Option<Url>, Url), String> {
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

pub(super) fn npm_packument_url(base_url: &Url, lib: &Lib) -> std::result::Result<Url, String> {
    if lib.eco != "npm" {
        return Err(format!("expected npm ecosystem, got `{}`", lib.eco));
    }
    stack::validate_lib(lib)?;
    build_registry_url(base_url, &[&lib.name])
}

pub(super) fn npm_packument_homepage(
    json: &Value,
    exact_ver: Option<&str>,
    allow_loopback: bool,
) -> Option<String> {
    if let Some(v) = exact_ver
        && let Some(u) = valid_docs_url(json["versions"][v]["homepage"].as_str(), allow_loopback)
    {
        return Some(u);
    }
    if let Some(latest) = json["dist-tags"]["latest"].as_str()
        && let Some(u) = valid_docs_url(
            json["versions"][latest]["homepage"].as_str(),
            allow_loopback,
        )
    {
        return Some(u);
    }
    valid_docs_url(json["homepage"].as_str(), allow_loopback)
}

pub(super) fn go_docs_url(base_url: &Url, lib: &Lib) -> std::result::Result<Url, String> {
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

pub(super) fn valid_http_url(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    let u = Url::parse(s).ok()?;
    (u.scheme() == "https").then(|| s.to_string())
}

pub(super) fn valid_docs_url(raw: Option<&str>, allow_loopback: bool) -> Option<String> {
    if let Some(https) = valid_http_url(raw) {
        return Some(https);
    }
    if !allow_loopback {
        return None;
    }
    let s = raw?.trim();
    let u = Url::parse(s).ok()?;
    (u.scheme() == "http" && footnote_library::http::is_loopback_url(&u)).then(|| s.to_string())
}

pub(super) fn validate_resolved_docs_url(
    raw: String,
    allow_loopback: bool,
) -> std::result::Result<String, String> {
    let parsed = Url::parse(&raw).map_err(|e| format!("invalid documentation URL {raw}: {e}"))?;
    let safe_loopback = allow_loopback && footnote_library::http::is_loopback_url(&parsed);
    if !footnote_library::http::is_safe_url(&parsed, safe_loopback) {
        return Err(format!("refusing unsafe documentation URL: {raw}"));
    }
    Ok(raw)
}

pub(super) fn resolve_library_docs(
    agent: &ureq::Agent,
    lib: &Lib,
    npm_url: Option<&str>,
) -> std::result::Result<String, String> {
    stack::validate_lib(lib)?;
    let override_npm = lib.eco == "npm" && npm_url.is_some_and(|v| !v.trim().is_empty());
    let base = registry_base_with(&lib.eco, npm_url);
    let base_url = Url::parse(&base).map_err(|e| format!("invalid registry URL {base}: {e}"))?;
    let allow_loopback = if override_npm {
        footnote_library::http::is_loopback_url(&base_url)
    } else {
        registry_allows_loopback(&lib.eco, &base_url)
    };
    let resolved = match lib.eco.as_str() {
        "cargo" => resolve_crates_io(agent, &base_url, allow_loopback, lib)?,
        "pypi" => resolve_pypi(agent, &base_url, allow_loopback, lib)?,
        "npm" => resolve_npm(agent, &base_url, allow_loopback, lib)?,
        "go" => go_docs_url(&base_url, lib)?.into(),
        other => return Err(format!("unsupported ecosystem `{other}`")),
    };
    validate_resolved_docs_url(resolved, allow_loopback)
}

pub(super) fn resolve_crates_io(
    agent: &ureq::Agent,
    base_url: &Url,
    allow_loopback: bool,
    lib: &Lib,
) -> std::result::Result<String, String> {
    let (versioned_url, unversioned_url) = crates_io_urls(base_url, lib)?;
    if let Some(url) = versioned_url
        && let Some(json) = get_json(agent, &url, base_url, allow_loopback)?
        && let Some(u) = valid_docs_url(json["version"]["documentation"].as_str(), allow_loopback)
            .or_else(|| valid_docs_url(json["version"]["homepage"].as_str(), allow_loopback))
    {
        return Ok(u);
    }
    let Some(json) = get_json(agent, &unversioned_url, base_url, allow_loopback)? else {
        return Err(format!("crate `{}` not found on crates.io", lib.name));
    };
    valid_docs_url(json["crate"]["documentation"].as_str(), allow_loopback)
        .or_else(|| valid_docs_url(json["crate"]["homepage"].as_str(), allow_loopback))
        .ok_or_else(|| "no documentation URL in crates.io metadata".to_string())
}

pub(super) fn resolve_pypi(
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
                .and_then(|(_, v)| valid_docs_url(v.as_str(), allow_loopback))
            {
                return Ok(u);
            }
        }
    }
    valid_docs_url(info["docs_url"].as_str(), allow_loopback)
        .or_else(|| valid_docs_url(info["home_page"].as_str(), allow_loopback))
        .ok_or_else(|| "no documentation URL in PyPI metadata".to_string())
}

pub(super) fn resolve_npm(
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
    if let Some(v) = exact_ver {
        let ver_url = build_registry_url(base_url, &[&lib.name, v])?;
        if let Some(json) = get_json(agent, &ver_url, base_url, allow_loopback)?
            && let Some(u) = valid_docs_url(json["homepage"].as_str(), allow_loopback)
        {
            return Ok(u);
        }
    }
    let latest_url = build_registry_url(base_url, &[&lib.name, "latest"])?;
    if let Some(json) = get_json(agent, &latest_url, base_url, allow_loopback)?
        && let Some(u) = valid_docs_url(json["homepage"].as_str(), allow_loopback)
    {
        return Ok(u);
    }
    let packument_url = npm_packument_url(base_url, lib)?;
    let Some(json) = get_json(agent, &packument_url, base_url, allow_loopback)? else {
        return Err(format!("package `{}` not found on npm", lib.name));
    };
    npm_packument_homepage(&json, exact_ver, allow_loopback)
        .ok_or_else(|| "no homepage URL in npm metadata".to_string())
}

#[cfg(test)]
mod tests {
    use super::registry_config;

    #[test]
    fn registry_configuration_covers_supported_ecosystems() {
        assert_eq!(
            registry_config("cargo"),
            Some(("FOOTNOTE_CRATES_IO_URL", "https://crates.io"))
        );
        assert_eq!(
            registry_config("pypi"),
            Some(("FOOTNOTE_PYPI_URL", "https://pypi.org"))
        );
        assert_eq!(
            registry_config("npm"),
            Some(("FOOTNOTE_NPM_URL", "https://registry.npmjs.org"))
        );
        assert_eq!(
            registry_config("go"),
            Some(("FOOTNOTE_GO_DOCS_URL", "https://pkg.go.dev"))
        );
        assert_eq!(registry_config("other"), None);
    }

    #[test]
    fn valid_http_url_rejects_plaintext_http() {
        assert_eq!(super::valid_http_url(Some("http://example.com/docs")), None);
        assert_eq!(
            super::valid_http_url(Some("https://example.com/docs")),
            Some("https://example.com/docs".to_string())
        );
    }
}
