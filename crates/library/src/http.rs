use std::{net::IpAddr, time::Duration};
use url::Url;

/// Read a response as text up to the caller's byte limit.
/// The limit applies to the raw bytes. They are decoded with the declared charset (a BOM wins),
/// and invalid sequences become U+FFFD instead of failing the read.
pub fn read_text(body: &mut ureq::Body, max_bytes: u64) -> Result<String, ureq::Error> {
    let encoding = body
        .charset()
        .and_then(|label| encoding_rs::Encoding::for_label(label.as_bytes()))
        .unwrap_or(encoding_rs::UTF_8);
    let bytes = body.with_config().limit(max_bytes).read_to_vec()?;
    Ok(encoding.decode(&bytes).0.into_owned())
}

/// Most requests in flight to one host.
pub const MAX_CONCURRENCY: usize = 8;
/// Most HTTP redirect hops followed manually after validating every hop against SSRF rules.
const MAX_REDIRECTS: usize = 5;

pub(crate) const TLS_PROVIDER: ureq::tls::TlsProvider = ureq::tls::TlsProvider::Rustls;

/// The rustls crypto provider of every agent built here: ring, the only one compiled in.
#[expect(
    deprecated,
    reason = "rustls wants post-quantum key exchange, which needs aws-lc-rs; ring is our only provider"
)]
fn ring_provider() -> std::sync::Arc<rustls::crypto::CryptoProvider> {
    std::sync::Arc::new(rustls::crypto::ring::default_provider())
}

/// Build an HTTP agent that pins TLS to rustls + platform verifier, disables forward proxies, disables automatic redirects,
/// and validates every DNS resolution against SSRF private/special IP ranges (failing closed on loopback).
pub fn pinned_agent(timeout: Duration, user_agent: &str) -> ureq::Agent {
    pinned_agent_with_loopback(timeout, user_agent, false)
}

/// Build an HTTP agent with the same TLS, proxy, redirect, and SSRF guarantees as [`pinned_agent`],
/// optionally permitting explicit loopback targets when `allow_loopback` is true.
pub fn pinned_agent_with_loopback(
    timeout: Duration,
    user_agent: &str,
    allow_loopback: bool,
) -> ureq::Agent {
    use ureq::tls::{RootCerts, TlsConfig};
    // System roots, not ureq's bundled Mozilla list: fastapi.tiangolo.com fails against the bundle, and companies add their own roots.
    // rustls, not the Windows TLS stack: Cloudflare answers the latter with a challenge (HTTP 429, `cf-mitigated`) on Read the Docs and
    // Pallets sites (jinja, flask), so no page could be crawled (DOCS-SPHINX-2026-11-19.md).
    let config = ureq::Agent::config_builder()
        // A forward proxy would resolve the target itself, outside our address policy.
        .proxy(None)
        .tls_config(
            TlsConfig::builder()
                .provider(TLS_PROVIDER)
                .root_certs(RootCerts::PlatformVerifier)
                .unversioned_rustls_crypto_provider(ring_provider())
                .build(),
        )
        .max_idle_connections_per_host(MAX_CONCURRENCY)
        .max_idle_connections(MAX_CONCURRENCY * 2)
        .timeout_global(Some(timeout))
        .max_redirects(0)
        .user_agent(user_agent)
        .http_status_as_error(false)
        .build();
    ureq::Agent::with_parts(
        config,
        ureq::unversioned::transport::DefaultConnector::default(),
        CrawlResolver { allow_loopback },
    )
}

#[derive(Debug)]
pub(crate) struct CrawlResolver {
    allow_loopback: bool,
}

impl ureq::unversioned::resolver::Resolver for CrawlResolver {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> std::result::Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        let addresses = ureq::unversioned::resolver::DefaultResolver::default()
            .resolve(uri, config, timeout)?;
        let local = self.allow_loopback && uri.host().is_some_and(loopback_name);
        if addresses.iter().any(|a| {
            if local {
                !a.ip().is_loopback()
            } else {
                is_private_or_special_ip(a.ip())
            }
        }) {
            return Err(ureq::Error::HostNotFound);
        }
        Ok(addresses)
    }
}

pub(crate) fn is_private_or_special_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            let this_network = o[0] == 0;
            let cgnat = o[0] == 100 && (o[1] & 0b1100_0000) == 64;
            let ietf_protocol = o[0] == 192 && o[1] == 0 && o[2] == 0;
            let deprecated_6to4_relay = o[..3] == [192, 88, 99];
            let benchmarking = o[0] == 198 && (o[1] & 0xfe) == 18;
            this_network
                || o[0] >= 240
                || v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_documentation()
                || cgnat
                || ietf_protocol
                || deprecated_6to4_relay
                || benchmarking
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_private_or_special_ip(IpAddr::V4(v4));
            }
            let [a, b, c, d, e, f, _, _] = v6.segments();
            let unique_local = a & 0xfe00 == 0xfc00;
            let link_or_site_local = matches!(a & 0xffc0, 0xfe80 | 0xfec0);
            let special = matches!(
                [a, b, c, d, e, f],
                [0, 0, 0, 0, 0, 0]           // IPv4-compatible, unspecified and loopback
                    | [0, 0, 0, 0, 0xffff, 0]  // IPv4-translated
                    | [0x64, 0xff9b, 0, 0, 0, 0] // NAT64 well-known prefix
                    | [0x64, 0xff9b, 1, _, _, _] // NAT64 local-use prefix
                    | [0x100, 0, 0, 0, _, _]    // discard-only
                    | [0x2001, 0 | 0xdb8, _, _, _, _] // Teredo and documentation
                    | [0x2002, _, _, _, _, _] // 6to4
            );
            v6.is_multicast() || unique_local || link_or_site_local || special
        }
    }
}

pub(crate) fn is_loopback_host(url: &Url) -> bool {
    url.host_str().is_some_and(loopback_name)
}

/// True when `url` targets `localhost` or a loopback IP literal.
pub fn is_loopback_url(url: &Url) -> bool {
    is_loopback_host(url)
}

pub(crate) fn loopback_name(host: &str) -> bool {
    let h = host.trim_end_matches('.').trim_matches(['[', ']']);
    h.eq_ignore_ascii_case("localhost")
        || h.rsplit_once('.')
            .is_some_and(|(_, label)| label.eq_ignore_ascii_case("localhost"))
        || h.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Reject non-http(s) URLs and any private, loopback, link-local, or cloud-metadata address unless the crawl itself
/// started explicitly on loopback (e.g. local test servers).
pub(crate) fn validate_target(url: &Url, allow_loopback: bool) -> bool {
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    if loopback_name(host) {
        return allow_loopback;
    }
    let clean = host.trim_matches(|c| c == '[' || c == ']');
    if let Ok(ip) = clean.parse::<IpAddr>() {
        return !is_private_or_special_ip(ip);
    }
    // Literal IPv4/IPv6 in URL forms like 0x7f000001 or decimal are already normalized by `url::Url` to dotted IPv4.
    // The transport validates and uses the same DNS answer when it connects.
    true
}

/// Validate `url` against SSRF rules (and allow loopback only when `allow_loopback` is true).
pub fn is_safe_url(url: &Url, allow_loopback: bool) -> bool {
    validate_target(url, allow_loopback)
}

/// Canonical `scheme://host:port` token (using known default port when omitted) for pinning redirects.
pub fn pinned_host_for(url: &Url) -> Option<String> {
    let host = url.host_str()?.to_ascii_lowercase();
    let port = url.port_or_known_default()?;
    Some(format!(
        "{}://{host}:{port}",
        url.scheme().to_ascii_lowercase()
    ))
}

pub(crate) fn host_matches(url: &Url, allowed: &str) -> bool {
    let Some(url_host) = url.host_str().map(str::to_ascii_lowercase) else {
        return false;
    };
    let allow = allowed.trim().to_ascii_lowercase();
    if allow.is_empty() {
        return false;
    }
    let allow = if let Some((scheme, rest)) = allow.split_once("://") {
        if !url.scheme().eq_ignore_ascii_case(scheme) {
            return false;
        }
        rest
    } else {
        allow.as_str()
    };
    if let Some(rest) = allow.strip_prefix('[') {
        if let Some((ip, tail)) = rest.split_once(']') {
            let bracketed = format!("[{ip}]");
            if let Some(port_s) = tail.strip_prefix(':') {
                let Ok(port) = port_s.parse::<u16>() else {
                    return false;
                };
                return url_host == bracketed && url.port_or_known_default() == Some(port);
            }
            return tail.is_empty() && url_host == bracketed;
        }
        return false;
    }
    if let Some((allow_host, port_s)) = allow.split_once(':')
        && !port_s.contains(':')
        && let Ok(port) = port_s.parse::<u16>()
    {
        return url_host == allow_host && url.port_or_known_default() == Some(port);
    }
    url_host == allow || url_host.trim_matches(|c| c == '[' || c == ']') == allow
}

pub(crate) fn validate_hop_url(
    url: &Url,
    allow_loopback: bool,
    allowed_hosts: Option<&[String]>,
    https_only: bool,
) -> std::result::Result<(), ureq::Error> {
    if https_only && url.scheme() != "https" {
        return Err(ureq::Error::StatusCode(403));
    }
    if !validate_target(url, allow_loopback) {
        return Err(ureq::Error::StatusCode(403));
    }
    if let Some(hosts) = allowed_hosts
        && !hosts.iter().any(|h| host_matches(url, h))
    {
        return Err(ureq::Error::StatusCode(403));
    }
    Ok(())
}

/// Where a request and its redirects may go.
struct HopPolicy<'a> {
    allow_loopback: bool,
    allowed_hosts: Option<&'a [String]>,
    https_only: bool,
}

/// Issue an HTTP GET while validating every redirect hop (max `MAX_REDIRECTS`) against SSRF rules, optional host
/// pinning, optional HTTPS-only enforcement, and then `allow_redirect`, all before connecting. `url` itself is not
/// passed to `allow_redirect`. A refused hop is `StatusCode(403)`.
fn call_validated_inner(
    agent: &ureq::Agent,
    url: &Url,
    policy: &HopPolicy<'_>,
    etag: Option<&str>,
    last_modified: Option<&str>,
    allow_redirect: &mut dyn FnMut(&Url) -> bool,
) -> std::result::Result<(ureq::http::Response<ureq::Body>, Url), ureq::Error> {
    let https_only = policy.https_only || url.scheme() == "https";
    let mut cur = url.clone();
    for hop in 0..=MAX_REDIRECTS {
        validate_hop_url(
            &cur,
            policy.allow_loopback,
            policy.allowed_hosts,
            https_only,
        )?;
        if hop > 0 && !allow_redirect(&cur) {
            return Err(ureq::Error::StatusCode(403));
        }
        let mut req = agent.get(cur.as_str());
        if hop == 0 {
            if let Some(e) = etag {
                req = req.header("If-None-Match", e);
            }
            if let Some(m) = last_modified {
                req = req.header("If-Modified-Since", m);
            }
        }
        let resp = req.call()?;
        let status = resp.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let Some(loc) = resp.headers().get("location").and_then(|v| v.to_str().ok()) else {
                return Ok((resp, cur));
            };
            let Ok(next) = cur.join(loc.trim()) else {
                return Err(ureq::Error::StatusCode(400));
            };
            cur = next;
            continue;
        }
        return Ok((resp, cur));
    }
    Err(ureq::Error::TooManyRedirects)
}

pub(crate) fn call_validated(
    agent: &ureq::Agent,
    url: &Url,
    allow_loopback: bool,
    allowed_hosts: Option<&[String]>,
    etag: Option<&str>,
    last_modified: Option<&str>,
) -> std::result::Result<(ureq::http::Response<ureq::Body>, Url), ureq::Error> {
    call_validated_hops(
        agent,
        url,
        allow_loopback,
        allowed_hosts,
        etag,
        last_modified,
        &mut |_| true,
    )
}

/// [`call_validated`] that also asks `allow_redirect` about every redirect target before requesting it.
pub(crate) fn call_validated_hops(
    agent: &ureq::Agent,
    url: &Url,
    allow_loopback: bool,
    allowed_hosts: Option<&[String]>,
    etag: Option<&str>,
    last_modified: Option<&str>,
    allow_redirect: &mut dyn FnMut(&Url) -> bool,
) -> std::result::Result<(ureq::http::Response<ureq::Body>, Url), ureq::Error> {
    let policy = HopPolicy {
        allow_loopback,
        allowed_hosts,
        https_only: false,
    };
    call_validated_inner(agent, url, &policy, etag, last_modified, allow_redirect)
}

/// Issue a validated HTTP GET (no conditional headers) enforcing SSRF rules and optional `allowed_hosts` pinning.
pub fn get_validated(
    agent: &ureq::Agent,
    url: &Url,
    allow_loopback: bool,
    allowed_hosts: Option<&[String]>,
) -> std::result::Result<(ureq::http::Response<ureq::Body>, Url), ureq::Error> {
    call_validated(agent, url, allow_loopback, allowed_hosts, None, None)
}

/// Issue a validated HTTPS-only HTTP GET enforcing SSRF rules, blocking HTTPS->HTTP redirect downgrades, and
/// enforcing optional `allowed_hosts` pinning.
pub fn get_validated_https(
    agent: &ureq::Agent,
    url: &Url,
    allow_loopback: bool,
    allowed_hosts: Option<&[String]>,
) -> std::result::Result<(ureq::http::Response<ureq::Body>, Url), ureq::Error> {
    let policy = HopPolicy {
        allow_loopback,
        allowed_hosts,
        https_only: true,
    };
    call_validated_inner(agent, url, &policy, None, None, &mut |_| true)
}

#[cfg(test)]
mod tests {
    /// The provider is set by hand (`ureq/rustls-no-provider`); without it ureq panics on the first HTTPS connection.
    #[test]
    fn pinned_agent_starts_a_tls_handshake() {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("https://{}/", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let mut first = [0u8; 1];
            listener.accept().unwrap().0.read_exact(&mut first).unwrap();
            first[0]
        });
        let agent = super::pinned_agent_with_loopback(
            std::time::Duration::from_secs(10),
            "footnote-test",
            true,
        );
        assert!(agent.get(&url).call().is_err());
        assert_eq!(server.join().unwrap(), 0x16, "a TLS handshake record");
    }

    #[test]
    fn read_text_applies_the_callers_body_limit() {
        let body = || ureq::Body::builder().data(b"fixed text".to_vec());
        assert_eq!(super::read_text(&mut body(), 32).unwrap(), "fixed text");
        assert!(super::read_text(&mut body(), 4).is_err());
    }

    #[test]
    fn read_text_decodes_the_declared_charset() {
        let mut body = ureq::Body::builder()
            .charset("iso-8859-1")
            .data(b"caf\xe9 cr\xe8me".to_vec());
        assert_eq!(super::read_text(&mut body, 32).unwrap(), "café crème");
    }

    #[test]
    fn read_text_replaces_invalid_utf8_without_a_charset() {
        let mut body = ureq::Body::builder().data(b"caf\xe9 ok".to_vec());
        assert_eq!(super::read_text(&mut body, 32).unwrap(), "caf\u{fffd} ok");
    }

    #[test]
    fn read_text_limits_raw_bytes_before_decoding() {
        let mut body = ureq::Body::builder()
            .charset("iso-8859-1")
            .data(vec![0xe9; 64]);
        assert!(super::read_text(&mut body, 32).is_err());
    }
}
