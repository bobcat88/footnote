use super::html::{quarantine_reason, sanitize_raw_markdown};
use super::transport::{
    Fetch, MAX_BYTES, MAX_SITEMAP_URLS, MAX_SUB_SITEMAPS, allows_redirect, call_validated,
    call_validated_hops, fetch, retry_after,
};
use super::urls::{in_scope, markdown_links, normalize, same_origin, scope_dir};
use super::{
    Duration, HashMap, HashSet, OnceLock, Path, QuarantinedPage, Result, Url, Value, fs, json,
    thread,
};

/// What a discovery fetch must respect: robots.txt for the sitemap files themselves, and the crawl scope, so URLs outside
/// it never count against [`MAX_SITEMAP_URLS`].
#[derive(Clone, Copy, Default)]
pub(super) struct Guard<'a> {
    pub(super) robots: Option<&'a crate::robots::Robot>,
    pub(super) scope: Option<&'a Url>,
}

impl Guard<'_> {
    pub(super) fn allows_fetch(&self, url: &Url) -> bool {
        self.robots.is_none_or(|r| r.allowed_url(url))
    }

    fn in_scope(&self, url: &Url) -> bool {
        self.scope
            .is_none_or(|s| in_scope(&normalize(url.clone()), s, &None))
    }
}

/// True when the document's root XML element is `<sitemapindex>` (ignoring BOM, declarations, and comments).
fn is_sitemap_index(xml: &str) -> bool {
    let mut rest = xml.strip_prefix('\u{FEFF}').unwrap_or(xml);
    loop {
        rest = rest.trim_start();
        if let Some(after) = rest.strip_prefix("<?") {
            let Some(end) = after.find("?>") else {
                return false;
            };
            rest = &after[end + 2..];
        } else if let Some(after) = rest.strip_prefix("<!--") {
            let Some(end) = after.find("-->") else {
                return false;
            };
            rest = &after[end + 3..];
        } else if rest.starts_with("<!") {
            let Some(end) = rest.find('>') else {
                return false;
            };
            rest = &rest[end + 1..];
        } else {
            break;
        }
    }
    let Some(after) = rest.strip_prefix('<') else {
        return false;
    };
    let name_end = after
        .find(|c: char| c.is_ascii_whitespace() || matches!(c, '>' | '/'))
        .unwrap_or(after.len());
    let tag = &after[..name_end];
    let local = tag.rsplit_once(':').map_or(tag, |(_, local)| local);
    local.eq_ignore_ascii_case("sitemapindex")
}

/// Text of a sitemap body. Gzip is recognised by its magic bytes, because a `.xml.gz` file is usually served without
/// `Content-Encoding`. A hostile site cannot exhaust memory: at most `cap` decompressed bytes are kept, and a longer
/// document is cut there. `None` for a corrupt stream.
fn sitemap_text(
    bytes: &[u8],
    encoding: &'static encoding_rs::Encoding,
    cap: u64,
) -> Option<String> {
    use std::io::Read;
    if !bytes.starts_with(&[0x1f, 0x8b]) {
        return Some(encoding.decode(bytes).0.into_owned());
    }
    let mut xml = Vec::new();
    flate2::read::MultiGzDecoder::new(bytes)
        .take(cap)
        .read_to_end(&mut xml)
        .ok()?;
    Some(encoding.decode(&xml).0.into_owned())
}

/// Page URLs listed by the sitemap (`<loc>` entries; nested same-host sitemap indexes are followed once, capped).
#[expect(clippy::expect_used, reason = "static regex literal is infallible")]
pub(super) fn sitemap(
    agent: &ureq::Agent,
    root: &Url,
    allow_loopback: bool,
    allowed_hosts: Option<&[String]>,
    max_concurrency: usize,
    delay: Option<Duration>,
    guard: Guard<'_>,
) -> Vec<Url> {
    let get_sitemap = |url: &Url| {
        if !guard.allows_fetch(url) {
            return None;
        }
        if let Some(delay) = delay {
            thread::sleep(delay);
        }
        let (mut r, last) = call_validated_hops(
            agent,
            url,
            allow_loopback,
            allowed_hosts,
            None,
            None,
            &mut |hop| allows_redirect(guard.robots, hop),
        )
        .ok()?;
        if !r.status().is_success() {
            return None;
        }
        let encoding = declared_encoding(r.body());
        let bytes = r
            .body_mut()
            .with_config()
            .limit(MAX_BYTES)
            .read_to_vec()
            .ok()?;
        Some((sitemap_text(&bytes, encoding, MAX_BYTES)?, last))
    };
    static LOC: OnceLock<regex::Regex> = OnceLock::new();
    let loc = LOC
        .get_or_init(|| regex::Regex::new(r"<loc>\s*([^<\s]+)\s*</loc>").expect("valid pattern"));
    let mut out = Vec::new();
    let Ok(root_sitemap) = root.join("/sitemap.xml") else {
        return out;
    };
    let Some((xml, fetched_root)) = get_sitemap(&root_sitemap) else {
        return out;
    };
    let is_index = is_sitemap_index(&xml);
    let sitemap_key = |mut u: Url| {
        u.set_fragment(None);
        let _ = u.set_username("");
        let _ = u.set_password(None);
        u
    };
    let mut seen_subs = HashSet::new();
    seen_subs.insert(sitemap_key(root_sitemap));
    seen_subs.insert(sitemap_key(fetched_root));
    enum SitemapEntry {
        Direct(Url),
        Sub(usize),
    }
    let mut entries = Vec::new();
    let mut sub_urls = Vec::new();
    let mut direct_count = 0usize;
    for c in loc.captures_iter(&xml) {
        let Ok(u) = Url::parse(&c[1]) else { continue };
        if is_index {
            if !same_origin(&u, root) || sub_urls.len() >= MAX_SUB_SITEMAPS {
                continue;
            }
            if !seen_subs.insert(sitemap_key(u.clone())) {
                continue;
            }
            let idx = sub_urls.len();
            sub_urls.push(u);
            entries.push(SitemapEntry::Sub(idx));
        } else {
            if !guard.in_scope(&u) {
                continue;
            }
            if direct_count >= MAX_SITEMAP_URLS {
                break;
            }
            direct_count += 1;
            entries.push(SitemapEntry::Direct(u));
        }
    }
    let mut sub_results: Vec<Vec<Url>> = vec![Vec::new(); sub_urls.len()];
    if !sub_urls.is_empty() && direct_count < MAX_SITEMAP_URLS {
        let next_idx = std::sync::atomic::AtomicUsize::new(0);
        let total_locs = std::sync::atomic::AtomicUsize::new(direct_count);
        let workers = max_concurrency.min(sub_urls.len());
        let results = thread::scope(|scope| {
            let handles: Vec<_> = (0..workers)
                .map(|_| {
                    scope.spawn(|| {
                        let mut local = Vec::new();
                        loop {
                            if total_locs.load(std::sync::atomic::Ordering::Relaxed)
                                >= MAX_SITEMAP_URLS
                            {
                                break;
                            }
                            let idx = next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let Some(u) = sub_urls.get(idx) else {
                                break;
                            };
                            if let Some((inner, _)) = get_sitemap(u) {
                                let mut urls = Vec::new();
                                for c in loc.captures_iter(&inner) {
                                    let Ok(parsed) = Url::parse(&c[1]) else {
                                        continue;
                                    };
                                    if !guard.in_scope(&parsed) {
                                        continue;
                                    }
                                    if total_locs.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                                        >= MAX_SITEMAP_URLS
                                    {
                                        break;
                                    }
                                    urls.push(parsed);
                                }
                                local.push((idx, urls));
                            }
                        }
                        local
                    })
                })
                .collect();
            handles
                .into_iter()
                .flat_map(|handle| handle.join().unwrap_or_default())
                .collect::<Vec<_>>()
        });
        for (idx, urls) in results {
            sub_results[idx] = urls;
        }
    }
    for entry in entries {
        if out.len() >= MAX_SITEMAP_URLS {
            break;
        }
        match entry {
            SitemapEntry::Direct(url) => out.push(url),
            SitemapEntry::Sub(idx) => {
                let remaining = MAX_SITEMAP_URLS.saturating_sub(out.len());
                out.extend(
                    std::mem::take(&mut sub_results[idx])
                        .into_iter()
                        .take(remaining),
                );
            }
        }
    }
    out.into_iter().map(normalize).collect()
}

/// A Sphinx site's `objects.inv` beside its start page, with the folder its URIs are relative to. Fetched like the sitemap.
pub(super) fn inventory(
    agent: &ureq::Agent,
    scope: &Url,
    allow_loopback: bool,
    allowed_hosts: Option<&[String]>,
    guard: Guard<'_>,
) -> Option<(Vec<crate::miss::Object>, Url)> {
    let mut base = normalize(scope.clone());
    base.set_path(&format!("{}/", scope_dir(scope)));
    let inv = base.join("objects.inv").ok()?;
    if !guard.allows_fetch(&inv) {
        return None;
    }
    let (mut r, _) = call_validated_hops(
        agent,
        &inv,
        allow_loopback,
        allowed_hosts,
        None,
        None,
        &mut |hop| allows_redirect(guard.robots, hop),
    )
    .ok()?;
    if !r.status().is_success() {
        return None;
    }
    let bytes = r
        .body_mut()
        .with_config()
        .limit(MAX_BYTES)
        .read_to_vec()
        .ok()?;
    crate::miss::parse(&bytes).map(|o| (o, base))
}

/// Longest pause between two robots.txt attempts, whatever `Retry-After` asks for.
const ROBOTS_MAX_PAUSE: Duration = Duration::from_secs(5);
/// robots.txt tries before the site counts as unreachable.
const ROBOTS_ATTEMPTS: usize = 3;

/// The site's robots.txt rules: `Ok(None)` when it has none (404 and other 4xx, or an HTML page), `Err(reason)` when it
/// could not be read (429, 5xx, timeout, network error) after a few tries. RFC 9309 section 2.3.1.4 treats that as a
/// complete disallow, so callers must not crawl on `Err`.
pub(super) fn robots(
    agent: &ureq::Agent,
    site: &Url,
    allow_loopback: bool,
    allowed_hosts: Option<&[String]>,
) -> Result<Option<crate::robots::Robot>, String> {
    robots_with_pause(agent, site, allow_loopback, allowed_hosts, ROBOTS_MAX_PAUSE)
}

/// Content type (lowercased) and text of a successful robots.txt response, reading at most
/// [`MAX_ROBOTS_BYTES`](crate::robots::MAX_ROBOTS_BYTES). A longer body is not an error: RFC 9309 section 2.5 lets a
/// crawler parse only the first part, so the rest is left unread.
fn robots_body(r: &mut ureq::http::Response<ureq::Body>) -> Option<(String, String)> {
    let kind = r
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let body = read_capped_text(r.body_mut(), crate::robots::MAX_ROBOTS_BYTES)?;
    Some((kind, body))
}

/// The charset a response declares, UTF-8 otherwise.
fn declared_encoding(body: &ureq::Body) -> &'static encoding_rs::Encoding {
    body.charset()
        .and_then(|label| encoding_rs::Encoding::for_label(label.as_bytes()))
        .unwrap_or(encoding_rs::UTF_8)
}

/// Up to `max_bytes` of `body` decoded with its declared charset (UTF-8 otherwise); never reads past the cap.
fn read_capped_text(body: &mut ureq::Body, max_bytes: usize) -> Option<String> {
    use std::io::Read;
    let encoding = declared_encoding(body);
    let mut bytes = Vec::new();
    body.with_config()
        .limit(u64::MAX)
        .reader()
        .take(max_bytes as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(encoding.decode(&bytes).0.into_owned())
}

pub(super) fn robots_with_pause(
    agent: &ureq::Agent,
    site: &Url,
    allow_loopback: bool,
    allowed_hosts: Option<&[String]>,
    max_pause: Duration,
) -> Result<Option<crate::robots::Robot>, String> {
    let Ok(url) = site.join("/robots.txt") else {
        return Ok(None);
    };
    let mut why = String::new();
    for attempt in 0..ROBOTS_ATTEMPTS {
        let mut pause = Duration::from_secs(1);
        match call_validated(agent, &url, allow_loopback, allowed_hosts, None, None) {
            Err(ureq::Error::StatusCode(403)) => {
                return Err(format!(
                    "refusing cross-host or disallowed redirect from {site}"
                ));
            }
            Err(ureq::Error::HostNotFound) => {
                return Err(format!(
                    "refusing to crawl host resolving to private or unresolvable address: {site}"
                ));
            }
            Err(e) => why = format!("request failed: {e}"),
            Ok((mut r, _)) => {
                let status = r.status();
                if status == 429 || status.is_server_error() {
                    why = format!("HTTP {}", status.as_u16());
                    pause = retry_after(&r);
                } else if !status.is_success() {
                    return Ok(None); // 404, 410, 403 and the like: the site has no robots.txt
                } else if let Some((kind, body)) = robots_body(&mut r) {
                    // some sites answer a missing robots.txt with an HTML page
                    return Ok((!kind.contains("html"))
                        .then(|| crate::robots::Robot::parse("FootnoteDocs", &body)));
                } else {
                    why = "the body could not be read".to_string();
                }
            }
        }
        if attempt + 1 < ROBOTS_ATTEMPTS {
            thread::sleep(pause.min(max_pause));
        }
    }
    Err(why)
}

pub(super) const URL_SEEN: u8 = 1 << 0;
pub(super) const URL_TAKEN: u8 = 1 << 1;
pub(super) const URL_LINKED: u8 = 1 << 2;

/// Single-table bitflags replacing separate `seen`, `taken`, and `linked_seen` sets.
#[derive(Default)]
pub(super) struct UrlFlags {
    bits: HashMap<String, u8>,
}

impl UrlFlags {
    pub(super) fn set(&mut self, url: &str, flag: u8) -> bool {
        if let Some(entry) = self.bits.get_mut(url) {
            if (*entry & flag) != 0 {
                return false;
            }
            *entry |= flag;
            true
        } else {
            self.bits.insert(url.to_string(), flag);
            true
        }
    }

    pub(super) fn mark_seen(&mut self, url: &str) -> bool {
        self.set(url, URL_SEEN)
    }

    pub(super) fn mark_taken(&mut self, url: &str) -> bool {
        self.set(url, URL_TAKEN)
    }

    pub(super) fn is_taken(&self, url: &str) -> bool {
        self.bits.get(url).is_some_and(|b| (*b & URL_TAKEN) != 0)
    }

    pub(super) fn mark_linked_and_seen(&mut self, url: &str) -> bool {
        if let Some(entry) = self.bits.get_mut(url) {
            if (*entry & URL_LINKED) != 0 {
                return false;
            }
            *entry |= URL_LINKED | URL_SEEN;
            true
        } else {
            self.bits.insert(url.to_string(), URL_LINKED | URL_SEEN);
            true
        }
    }

    pub(super) fn clear_taken(&mut self, url: &str) {
        if let Some(entry) = self.bits.get_mut(url) {
            *entry &= !URL_TAKEN;
        }
    }
}

#[cfg(test)]
impl UrlFlags {
    pub(super) fn is_seen(&self, url: &str) -> bool {
        self.bits.get(url).is_some_and(|b| (*b & URL_SEEN) != 0)
    }

    pub(super) fn is_linked(&self, url: &str) -> bool {
        self.bits.get(url).is_some_and(|b| (*b & URL_LINKED) != 0)
    }
}

pub(super) struct SeedDiscovery {
    pub(super) seeds: Vec<Url>,
    pub(super) via_llms: usize,
    pub(super) via_sitemap: usize,
    pub(super) quarantined: Vec<QuarantinedPage>,
}

/// Seeds taken from an inventory per page of the crawl budget (seeds beyond `max_pages` only matter when some fail).
const INVENTORY_SEEDS_PER_PAGE: usize = 4;

/// How fast discovery may fetch and how many seeds it may keep.
pub(super) struct SeedLimits {
    pub(super) delay: Option<Duration>,
    pub(super) concurrency: usize,
    pub(super) max_pages: usize,
}

/// Discovery: `llms.txt` beside the start page and at the root, then the sitemap, landing/start, and Sphinx `objects.inv`.
pub(super) fn discover_seeds(
    agent: &ureq::Agent,
    start: &Url,
    landing: Option<Url>,
    allow_loopback: bool,
    pinned_ref: Option<&[String]>,
    limits: SeedLimits,
    robots: Option<&crate::robots::Robot>,
) -> SeedDiscovery {
    let guard = Guard {
        robots,
        scope: Some(start),
    };
    let SeedLimits {
        delay,
        concurrency,
        max_pages,
    } = limits;
    let llms_cap = max_pages
        .saturating_mul(INVENTORY_SEEDS_PER_PAGE)
        .min(MAX_SITEMAP_URLS);
    let mut quarantined: Vec<QuarantinedPage> = Vec::new();
    let mut seeds = Vec::new();
    let mut llms_base = normalize(start.clone());
    llms_base.set_path(&format!("{}/", scope_dir(start)));
    let mut llms_urls = HashSet::new();
    let llms_urls: Vec<_> = [llms_base.join("llms.txt"), llms_base.join("/llms.txt")]
        .into_iter()
        .flatten()
        .filter(|url| llms_urls.insert(url.clone()))
        .collect();
    let load_llms = |llms: Url| {
        if !guard.allows_fetch(&llms) {
            return None;
        }
        if let Some(delay) = delay {
            thread::sleep(delay);
        }
        let Fetch::Page(page) = fetch(agent, &llms, allow_loopback, pinned_ref, robots) else {
            return None;
        };
        if page.kind.contains("html") {
            return None;
        }
        let (clean_txt, hidden) = sanitize_raw_markdown(&page.body);
        if let Some(reason) = quarantine_reason(&clean_txt, &hidden) {
            return Some((
                Vec::new(),
                Some(QuarantinedPage::new(&page.last, page.validators, reason)),
            ));
        }
        Some((
            markdown_links(&page.last, &clean_txt)
                .into_iter()
                .map(normalize)
                .filter(|url| guard.in_scope(url))
                .take(llms_cap)
                .collect(),
            None,
        ))
    };
    let load_sitemap = |workers| {
        sitemap(
            agent,
            start,
            allow_loopback,
            pinned_ref,
            workers,
            delay,
            guard,
        )
    };
    let load_inventory = || {
        if let Some(delay) = delay {
            thread::sleep(delay);
        }
        inventory(agent, start, allow_loopback, pinned_ref, guard)
    };
    let load_llms_batch = || {
        llms_urls
            .into_iter()
            .filter_map(load_llms)
            .collect::<Vec<_>>()
    };
    // Reserve one slot for both kinds of hints so sitemap workers cannot exceed the initial level.
    let (llms_results, from_sitemap, inv_result) = if concurrency > 1 {
        thread::scope(|scope| {
            let hints = scope.spawn(|| (load_llms_batch(), load_inventory()));
            let from_sitemap = load_sitemap(concurrency - 1);
            let (llms_results, inv_result) = hints.join().unwrap_or_default();
            (llms_results, from_sitemap, inv_result)
        })
    } else {
        (load_llms_batch(), load_sitemap(1), load_inventory())
    };
    let mut via_llms = 0;
    for (found, quarantine) in llms_results {
        if let Some(quarantine) = quarantine {
            quarantined.push(quarantine);
            continue;
        }
        let room = llms_cap.saturating_sub(via_llms);
        let before = seeds.len();
        seeds.extend(found.into_iter().take(room));
        via_llms += seeds.len() - before;
    }
    let via_sitemap = from_sitemap.len();
    seeds.extend(landing);
    seeds.push(start.clone());
    seeds.extend(from_sitemap);
    // Sphinx: every documented object's page, so API pages nothing links to are still crawled. Capped at a few times
    // `max_pages` so a hostile inventory cannot grow the seed list past what the crawl could ever fetch.
    if let Some((objects, base)) = inv_result {
        seeds.extend(crate::miss::pages(
            objects.iter().map(|o| o.uri.as_str()),
            &base,
            max_pages.saturating_mul(INVENTORY_SEEDS_PER_PAGE),
        ));
    }
    SeedDiscovery {
        seeds,
        via_llms,
        via_sitemap,
        quarantined,
    }
}

pub(super) fn write_crawl_manifests(
    out: &Path,
    start: &Url,
    max_pages: usize,
    urls: &serde_json::Map<String, Value>,
    meta: &serde_json::Map<String, Value>,
    quarantined: &[QuarantinedPage],
) -> Result<()> {
    let urls_path = out.join("urls.json");
    let refresh_path = out.join("refresh.json");
    let quarantined_path = out.join("quarantined.json");
    footnote_core::no_links(&urls_path)?;
    footnote_core::no_links(&refresh_path)?;
    footnote_core::no_links(&quarantined_path)?;
    fs::write(&urls_path, serde_json::to_string_pretty(urls)?)?;
    fs::write(
        &refresh_path,
        serde_json::to_string_pretty(
            &json!({"scope": start.as_str(), "max_pages": max_pages, "pages": meta}),
        )?,
    )?;
    if quarantined.is_empty() {
        let _ = fs::remove_file(&quarantined_path);
    } else {
        fs::write(
            &quarantined_path,
            serde_json::to_string_pretty(quarantined)?,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod sitemap_text_tests {
    use super::{MAX_BYTES, sitemap_text};
    use std::io::Write;

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut z = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        z.write_all(data).unwrap();
        z.finish().unwrap()
    }

    #[test]
    fn crawl_sitemap_plain_and_gzip_bodies_give_the_same_text() {
        let xml = "<urlset><url><loc>https://docs.test/a</loc></url></urlset>";
        for body in [xml.as_bytes().to_vec(), gzip(xml.as_bytes())] {
            assert_eq!(
                sitemap_text(&body, encoding_rs::UTF_8, MAX_BYTES).as_deref(),
                Some(xml)
            );
        }
    }

    #[test]
    fn crawl_sitemap_gzip_bomb_is_cut_at_the_cap() {
        let bomb = gzip(&vec![b' '; 4 * MAX_BYTES as usize]);
        assert!(bomb.len() < 64 * 1024, "{}", bomb.len());
        let text = sitemap_text(&bomb, encoding_rs::UTF_8, MAX_BYTES).unwrap();
        assert_eq!(text.len() as u64, MAX_BYTES);
    }

    #[test]
    fn crawl_sitemap_corrupt_gzip_body_is_refused() {
        assert!(sitemap_text(&[0x1f, 0x8b, 1, 2, 3], encoding_rs::UTF_8, MAX_BYTES).is_none());
    }
}

#[cfg(test)]
mod robots_cap_tests {
    use super::read_capped_text;
    use crate::robots::MAX_ROBOTS_BYTES;

    #[test]
    fn robots_body_is_read_up_to_the_cap_without_erroring() {
        let mut body = ureq::Body::builder().data(b"User-agent: *\n".to_vec());
        assert_eq!(
            read_capped_text(&mut body, MAX_ROBOTS_BYTES).as_deref(),
            Some("User-agent: *\n")
        );

        // A body far over the cap yields exactly its first `MAX_ROBOTS_BYTES` bytes.
        let mut big = ureq::Body::builder().data(vec![b'a'; MAX_ROBOTS_BYTES * 4]);
        let text = read_capped_text(&mut big, MAX_ROBOTS_BYTES).expect("capped read succeeds");
        assert_eq!(text.len(), MAX_ROBOTS_BYTES);
    }

    #[test]
    fn robots_body_cap_applies_to_raw_bytes_and_keeps_the_charset() {
        let mut body = ureq::Body::builder()
            .charset("iso-8859-1")
            .data(vec![0xe9; 64]);
        let text = read_capped_text(&mut body, 16).expect("capped read succeeds");
        assert_eq!(text.chars().count(), 16);
    }
}

#[cfg(test)]
mod llms_cap_tests {
    use super::{INVENTORY_SEEDS_PER_PAGE, SeedLimits, discover_seeds};
    use std::io::{Read, Write};
    use url::Url;

    #[test]
    fn llms_txt_filters_out_of_scope_and_caps_total_seeds() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut docs_body =
            String::from("- [Out](https://other.example/spam)\n- [Root](/outside)\n");
        for i in 0..30 {
            docs_body.push_str(&format!("- [Doc {i}](/docs/p{i}.md)\n"));
        }
        let mut root_body = String::new();
        for i in 0..30 {
            root_body.push_str(&format!("- [RootDoc {i}](/docs/r{i}.md)\n"));
        }
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let server_stop = std::sync::Arc::clone(&stop);
        let server = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            let _ = listener.set_nonblocking(true);
            while !server_stop.load(std::sync::atomic::Ordering::Acquire)
                && std::time::Instant::now() < deadline
            {
                let mut stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                        continue;
                    }
                    Err(_) => break,
                };
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(500)));
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                if server_stop.load(std::sync::atomic::Ordering::Acquire) {
                    break;
                }
                if n == 0 {
                    continue;
                }
                let path = String::from_utf8_lossy(&buf[..n])
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .to_string();
                let reply = if path == "/docs/llms.txt" {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{docs_body}",
                        docs_body.len()
                    )
                } else if path == "/llms.txt" {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{root_body}",
                        root_body.len()
                    )
                } else {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string()
                };
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        let agent = ureq::Agent::config_builder().build().into();
        let start = Url::parse(&format!("http://127.0.0.1:{port}/docs/")).unwrap();
        let max_pages = 3;
        let expected_cap = max_pages * INVENTORY_SEEDS_PER_PAGE;
        let found = discover_seeds(
            &agent,
            &start,
            None,
            true,
            None,
            SeedLimits {
                delay: None,
                concurrency: 1,
                max_pages,
            },
            None,
        );
        stop.store(true, std::sync::atomic::Ordering::Release);
        server.join().unwrap();
        assert_eq!(found.via_llms, expected_cap);
        assert!(
            found
                .seeds
                .iter()
                .all(|u| u.host_str() == Some("127.0.0.1") && u.path().starts_with("/docs/")),
            "out-of-scope llms.txt links leaked into seeds: {:?}",
            found.seeds
        );
    }
}
