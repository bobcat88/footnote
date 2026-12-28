use super::urls::normalize;
use super::{Deserialize, Duration, Serialize, SystemTime, UNIX_EPOCH, Url};
use crate::http;
pub(super) use crate::http::{
    call_validated, call_validated_hops, host_matches, is_loopback_host, pinned_host_for,
    validate_target,
};
#[cfg(test)]
pub(super) use crate::http::{is_private_or_special_ip, loopback_name, validate_hop_url};

pub(super) const AGENT: &str =
    "FootnoteDocs/0.1 (+https://gitlab.com/johanproust/footnote; local documentation index)";
pub(super) const MAX_BYTES: u64 = 8 * 1024 * 1024;
/// Most nested sub-sitemaps fetched from a sitemap index.
pub(super) const MAX_SUB_SITEMAPS: usize = 16;
/// Most `<loc>` URLs collected across a sitemap and its nested sub-sitemaps.
pub(super) const MAX_SITEMAP_URLS: usize = 50_000;

pub struct Options<'a> {
    pub start: &'a str,
    pub max_pages: usize,
    /// Pages whose URL matches are skipped (for example translated mirrors).
    pub exclude: Option<regex::Regex>,
    /// Requests in flight at the start (1 to MAX_CONCURRENCY), for example the level this host reached last time.
    pub concurrency: usize,
    /// When true (and `allowed_hosts` is `None`), refuse redirects to any host differing from the start URL's host.
    pub pin_host: bool,
    /// Explicit host allowlist (case-insensitive; `host` or `host:port`). When set, refuses any hop outside it.
    pub allowed_hosts: Option<Vec<String>>,
}

pub(super) fn agent_for(allow_loopback: bool) -> ureq::Agent {
    http::pinned_agent_with_loopback(Duration::from_secs(30), AGENT, allow_loopback)
}

pub(super) fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// What a page looked like when it was fetched: the cheap change check of `docs refresh` compares against it.
#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Debug)]
pub struct Validators {
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    /// sha256 of the fetched body, for servers that send neither header.
    pub hash: String,
    /// Unix timestamp in seconds when the page was fetched.
    #[serde(default)]
    pub fetched_at: u64,
}

/// Record for a page skipped during crawl/ingest due to clear imperative override or exfiltration cues.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct QuarantinedPage {
    pub url: String,
    pub sha256: String,
    pub fetched_at: u64,
    pub reason: String,
}

impl QuarantinedPage {
    pub(super) fn new(url: &Url, validators: Validators, reason: &str) -> Self {
        Self {
            url: url.as_str().to_string(),
            sha256: validators.hash,
            fetched_at: validators.fetched_at,
            reason: reason.to_string(),
        }
    }
}

/// Content types worth indexing; anything else is not a page.
pub(super) fn is_indexable_content_type(kind: &str) -> bool {
    kind.contains("html") || kind.contains("markdown") || kind.contains("text/plain")
}

/// False for an empty main content: probably rendered by JavaScript.
pub(super) fn has_enough_text(text: &str) -> bool {
    text.trim().len() >= 50
}

pub(super) struct FetchedPage {
    pub(super) body: String,
    pub(super) last: Url,
    pub(super) kind: String,
    pub(super) validators: Validators,
}

pub(super) enum Fetch {
    /// Body, final URL after redirects, content type, validators.
    Page(Box<FetchedPage>),
    /// The site asks us to slow down (429, 503) or did not answer in time; wait at least this long.
    SlowDown(Duration),
    Failed,
}

/// Whether robots.txt lets a redirect lead to `hop`: both the address requested and the normalized one a page is
/// stored under must be allowed.
pub(super) fn allows_redirect(robots: Option<&crate::robots::Robot>, hop: &Url) -> bool {
    robots.is_none_or(|r| r.allowed_url(hop) && r.allowed_url(&normalize(hop.clone())))
}

/// GET `url`. A redirect to a page `robots` disallows is `Failed`, and that page is not requested.
pub(super) fn fetch(
    agent: &ureq::Agent,
    url: &Url,
    allow_loopback: bool,
    allowed_hosts: Option<&[String]>,
    robots: Option<&crate::robots::Robot>,
) -> Fetch {
    let answer = call_validated_hops(
        agent,
        url,
        allow_loopback,
        allowed_hosts,
        None,
        None,
        &mut |hop| allows_redirect(robots, hop),
    );
    let (mut r, last) = match answer {
        Ok(pair) => pair,
        Err(ureq::Error::Timeout(_)) => return Fetch::SlowDown(Duration::from_secs(2)),
        Err(_) => return Fetch::Failed,
    };
    let status = r.status().as_u16();
    if status == 429 || status == 503 {
        return Fetch::SlowDown(retry_after(&r));
    }
    match page(&mut r, &last) {
        Some(p) => Fetch::Page(Box::new(p)),
        None => Fetch::Failed,
    }
}

/// The wait a response asks for with `Retry-After` (delta-seconds or IMF-fixdate), 2 s when absent, kept within 1 to 60 s.
pub(super) fn retry_after(r: &ureq::http::Response<ureq::Body>) -> Duration {
    retry_after_duration(
        r.headers().get("retry-after").and_then(|v| v.to_str().ok()),
        SystemTime::now(),
    )
}

pub(super) fn retry_after_duration(value: Option<&str>, now: SystemTime) -> Duration {
    let wait = value
        .and_then(|v| parse_retry_after(v, now))
        .unwrap_or(2)
        .clamp(1, 60);
    Duration::from_secs(wait)
}

/// Parse a `Retry-After` header value as delta-seconds or RFC 9110 HTTP-date (IMF-fixdate).
/// Returns raw seconds (0 if a date is in the past) or `None` if unparseable.
fn parse_retry_after(value: &str, now: SystemTime) -> Option<u64> {
    let trimmed = value.trim();
    if let Ok(secs) = trimmed.parse::<u64>() {
        return Some(secs);
    }
    let dt = time::OffsetDateTime::parse(trimmed, &time::format_description::well_known::Rfc2822)
        .ok()?;
    Some(
        SystemTime::from(dt)
            .duration_since(now)
            .map_or(0, |d| d.as_secs()),
    )
}

pub(super) fn page(r: &mut ureq::http::Response<ureq::Body>, url: &Url) -> Option<FetchedPage> {
    if !r.status().is_success() {
        return None;
    }
    let header = |r: &ureq::http::Response<ureq::Body>, k: &str| {
        r.headers()
            .get(k)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    let (etag, last_modified) = (header(r, "etag"), header(r, "last-modified"));
    let kind = r
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let last = url.clone();
    let body =
        crate::http::read_text_for_html(r.body_mut(), MAX_BYTES, kind.contains("html")).ok()?;
    let hash = footnote_core::hash(body.as_bytes());
    let fetched_at = now_unix();
    Some(FetchedPage {
        body,
        last,
        kind,
        validators: Validators {
            etag,
            last_modified,
            hash,
            fetched_at,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_parses_delta_seconds_and_clamps() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        assert_eq!(retry_after_duration(Some("5"), now), Duration::from_secs(5));
        assert_eq!(
            retry_after_duration(Some(" 12 "), now),
            Duration::from_secs(12)
        );
        assert_eq!(retry_after_duration(Some("0"), now), Duration::from_secs(1));
        assert_eq!(
            retry_after_duration(Some("120"), now),
            Duration::from_secs(60)
        );
    }

    #[test]
    fn retry_after_parses_imf_fixdate_ahead_and_past() {
        // 2023-11-14 22:13:20 UTC
        let now = SystemTime::from(
            time::OffsetDateTime::parse(
                "Tue, 14 Nov 2023 22:13:20 GMT",
                &time::format_description::well_known::Rfc2822,
            )
            .unwrap(),
        );
        assert_eq!(
            retry_after_duration(Some("Tue, 14 Nov 2023 22:13:25 GMT"), now),
            Duration::from_secs(5)
        );
        assert_eq!(
            retry_after_duration(Some("Tue, 14 Nov 2023 22:13:10 GMT"), now),
            Duration::from_secs(1)
        );
        assert_eq!(
            retry_after_duration(Some("Tue, 14 Nov 2023 22:15:20 GMT"), now),
            Duration::from_secs(60)
        );
    }

    #[test]
    fn retry_after_falls_back_to_two_seconds_on_missing_or_invalid() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        assert_eq!(retry_after_duration(None, now), Duration::from_secs(2));
        assert_eq!(
            retry_after_duration(Some("not-a-date"), now),
            Duration::from_secs(2)
        );
    }

    fn html_response(content_type: &str, bytes: &[u8]) -> ureq::http::Response<ureq::Body> {
        let mut builder =
            ureq::Body::builder().mime_type(content_type.split(';').next().unwrap().trim());
        if let Some(charset) = content_type
            .split(';')
            .skip(1)
            .find_map(|p| p.trim().strip_prefix("charset="))
        {
            builder = builder.charset(charset);
        }
        let body = builder.data(bytes.to_vec());
        ureq::http::Response::builder()
            .status(200)
            .header("content-type", content_type)
            .body(body)
            .unwrap()
    }

    #[test]
    fn page_decodes_windows_1252_declared_only_by_meta_charset() {
        let url = Url::parse("https://example.com/old.html").unwrap();
        let cases: &[&[u8]] = &[
            b"<html><head><meta charset=windows-1252></head><body>caf\xe9</body></html>",
            b"<html><head><meta charset=\"windows-1252\"></head><body>caf\xe9</body></html>",
            b"<html><head><META CHARSET='iso-8859-1'></head><body>caf\xe9</body></html>",
            b"<html><head><meta http-equiv=\"content-type\" content=\"text/html; charset=windows-1252\"></head><body>caf\xe9</body></html>",
            b"<html><head><meta content=\"text/html; charset='iso-8859-1'\" http-equiv=Content-Type></head><body>caf\xe9</body></html>",
        ];
        for raw in cases {
            let mut resp = html_response("text/html", raw);
            let fetched = page(&mut resp, &url).unwrap();
            assert!(
                fetched.body.contains("café"),
                "expected 'café' in {:?} for raw {:?}",
                fetched.body,
                raw
            );
        }
    }

    #[test]
    fn page_keeps_valid_utf8_even_with_wrong_meta_charset() {
        let url = Url::parse("https://example.com/utf8.html").unwrap();
        let raw = "<html><head><meta charset=\"windows-1252\"></head><body>café</body></html>";
        let mut resp = html_response("text/html", raw.as_bytes());
        let fetched = page(&mut resp, &url).unwrap();
        assert_eq!(fetched.body, raw);
    }

    #[test]
    fn page_prefers_header_charset_over_meta_charset() {
        let url = Url::parse("https://example.com/header.html").unwrap();
        // Header says utf-8, meta wrongly says windows-1252.
        let raw = b"<html><head><meta charset=\"windows-1252\"></head><body>caf\xe9</body></html>";
        let mut resp = html_response("text/html; charset=utf-8", raw);
        let fetched = page(&mut resp, &url).unwrap();
        assert!(
            fetched.body.contains("caf\u{fffd}"),
            "header charset=utf-8 must win over meta windows-1252: {:?}",
            fetched.body
        );
    }

    #[test]
    fn page_ignores_meta_charset_after_first_1024_bytes() {
        let url = Url::parse("https://example.com/late.html").unwrap();
        let mut raw = b"<html><head>".to_vec();
        raw.extend(std::iter::repeat_n(b' ', 1024));
        raw.extend_from_slice(b"<meta charset=\"windows-1252\"></head><body>caf\xe9</body></html>");
        let mut resp = html_response("text/html", &raw);
        let fetched = page(&mut resp, &url).unwrap();
        assert!(fetched.body.contains("caf\u{fffd}"));
    }

    #[test]
    fn page_maps_utf16_meta_charset_to_utf8() {
        let url = Url::parse("https://example.com/utf16.html").unwrap();
        let cases: &[&[u8]] = &[
            b"<html><head><meta charset=utf-16></head><body>caf\xe9</body></html>",
            b"<html><head><meta http-equiv=\"content-type\" content=\"text/html; charset=utf-16\"></head><body>caf\xe9</body></html>",
        ];
        for raw in cases {
            let mut resp = html_response("text/html", raw);
            let fetched = page(&mut resp, &url).unwrap();
            assert!(
                fetched.body.contains("<body>caf\u{fffd}</body>"),
                "meta charset=utf-16 must decode as UTF-8, not UTF-16 garbage: {:?}",
                fetched.body
            );
        }
    }
}
