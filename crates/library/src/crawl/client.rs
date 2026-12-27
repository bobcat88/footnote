use super::discovery::{Guard, inventory, robots, sitemap};
use super::html::extract_page_text;
use super::transport::{
    Fetch, FetchedPage, agent_for, allows_redirect, call_validated_hops, fetch, has_enough_text,
    is_indexable_content_type, is_loopback_host, page, pinned_host_for, retry_after,
    validate_target,
};
use super::urls::{in_scope, normalize, page_key};
use super::{Duration, HashMap, HashSet, Mutex, OnceLock, Url, Validators, VecDeque, thread};
use std::sync::{Arc, PoisonError};

/// A page seen again: what `docs refresh` learns per known page.
#[non_exhaustive]
pub enum Recheck {
    /// Not modified (HTTP 304) or the same body; the validators may have been renewed.
    Same(Validators),
    /// A new body: its Markdown, validators, and the links on it.
    Changed(String, Validators, Vec<Url>),
    /// The site says the page no longer exists (404, 410).
    Gone,
    /// The site asks us to slow down (429, 503); wait at least this long before retrying.
    SlowDown(Duration),
    /// No answer worth acting on (network error, not a page): keep what we have.
    Unreachable,
}

/// A page that was not in the index before.
pub struct Found {
    pub url: Url,
    pub text: String,
    pub validators: Validators,
}

/// One page read for a single request (`footnote fetch`): its text, and whether it was JSON (else Markdown or plain text).
pub struct PageRead {
    pub text: String,
    pub json: bool,
}

/// Page and sitemap requests in flight per host when robots.txt sets no `Crawl-delay`.
const PER_HOST: usize = 4;

/// One site's robots.txt as [`robots`] read it, filled on first use.
type SiteRules = Arc<OnceLock<Result<Option<crate::robots::Robot>, String>>>;

/// The crawler's HTTP client for refreshes: conditional requests per page, then link and sitemap discovery of new pages.
pub struct Client {
    public: ureq::Agent,
    loopback: OnceLock<ureq::Agent>,
    /// robots.txt per pinned host, read when a rechecked page first redirects there.
    redirect_rules: Mutex<HashMap<String, SiteRules>>,
}

pub(super) struct FetchPlan<'a> {
    scope: &'a Url,
    known: &'a HashSet<String>,
    queue: VecDeque<Url>,
    room: usize,
    expand: bool,
    allow_loopback: bool,
    /// The site's robots.txt as the caller read it; `None` when the site has none.
    robots: Option<&'a crate::robots::Robot>,
}

impl Default for Client {
    fn default() -> Self {
        Client {
            public: agent_for(false),
            loopback: OnceLock::new(),
            redirect_rules: Mutex::default(),
        }
    }
}

/// Convert a `robots.txt` `Crawl-delay` to a bounded [`Duration`], rejecting non-finite or
/// negative values and clamping finite delays to `0.0..=MAX_CRAWL_DELAY_SECS`.
pub(super) fn crawl_delay(robot: Option<&crate::robots::Robot>) -> Option<Duration> {
    let secs = robot?.delay?;
    if !secs.is_finite() || secs < 0.0 {
        return None;
    }
    Some(Duration::from_secs_f32(
        secs.clamp(0.0, crate::robots::MAX_CRAWL_DELAY_SECS),
    ))
}

/// Fetches a batch side by side; the results keep the order of the batch.
fn fetch_batch(
    agent: &ureq::Agent,
    batch: &[(Url, String)],
    allow_loopback: bool,
    pinned: Option<&[String]>,
    robots: Option<&crate::robots::Robot>,
) -> Vec<Fetch> {
    let get = |u: &Url| fetch(agent, u, allow_loopback, pinned, robots);
    if let [(u, _)] = batch {
        return vec![get(u)];
    }
    thread::scope(|s| {
        let handles: Vec<_> = batch.iter().map(|(u, _)| s.spawn(|| get(u))).collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or(Fetch::Failed))
            .collect()
    })
}

/// A fetched body as indexable text, with the links it holds; `None` for anything that is not a page or is quarantined.
pub(super) fn text_of(body: String, last: &Url, kind: &str) -> Option<(String, Vec<Url>)> {
    if !is_indexable_content_type(kind) {
        return None;
    }
    let (text, found, quarantine) = extract_page_text(&body, last, kind);
    if quarantine.is_some() {
        return None;
    }
    has_enough_text(&text).then_some((text, found))
}

impl Client {
    fn agent(&self, allow_loopback: bool) -> &ureq::Agent {
        if allow_loopback {
            self.loopback.get_or_init(|| agent_for(true))
        } else {
            &self.public
        }
    }

    /// Read `robots.txt` once for `scope` (best-effort) and return its bounded `Crawl-delay`, if any.
    /// Does not enforce disallow rules and returns `None` when `robots.txt` is absent or unreadable.
    #[must_use]
    pub fn crawl_delay_for(&self, scope: &str) -> Option<Duration> {
        let u = Url::parse(scope).ok()?;
        let host = pinned_host_for(&u)?;
        let allow_loopback = is_loopback_host(&u);
        let pinned = [host];
        let agent = self.agent(allow_loopback);
        let site = Arc::clone(
            self.redirect_rules
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(pinned[0].clone())
                .or_default(),
        );
        let rules = site
            .get_or_init(|| robots(agent, &u, allow_loopback, Some(&pinned)))
            .as_ref()
            .ok()?
            .as_ref();
        crawl_delay(rules)
    }

    /// One conditional GET (`If-None-Match`, `If-Modified-Since`); a 200 whose body hashes the same is also `Same`.
    /// Cross-host redirects are refused (`Recheck::Unreachable`) so cached pages cannot be overwritten by another domain.
    /// So are redirects robots.txt disallows, or that cannot be checked because it is unreadable; it is read only once a
    /// page redirects.
    #[must_use]
    pub fn recheck(&self, url: &str, v: &Validators) -> Recheck {
        let Ok(u) = Url::parse(url) else {
            return Recheck::Unreachable;
        };
        let Some(host) = pinned_host_for(&u) else {
            return Recheck::Unreachable;
        };
        let allow_loopback = is_loopback_host(&u);
        let pinned = [host];
        let agent = self.agent(allow_loopback);
        let Ok((mut r, last)) = call_validated_hops(
            agent,
            &u,
            allow_loopback,
            Some(&pinned),
            v.etag.as_deref(),
            v.last_modified.as_deref(),
            &mut |hop| {
                let site = Arc::clone(
                    self.redirect_rules
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .entry(pinned[0].clone())
                        .or_default(),
                );
                site.get_or_init(|| robots(agent, &u, allow_loopback, Some(&pinned)))
                    .as_ref()
                    .is_ok_and(|rules| allows_redirect(rules.as_ref(), hop))
            },
        ) else {
            return Recheck::Unreachable;
        };
        if pinned_host_for(&last).as_deref() != Some(pinned[0].as_str()) {
            return Recheck::Unreachable;
        }
        match r.status().as_u16() {
            304 => Recheck::Same(v.clone()),
            404 | 410 => Recheck::Gone,
            429 | 503 => Recheck::SlowDown(retry_after(&r)),
            _ => match page(&mut r, &last) {
                Some(p) if p.validators.hash == v.hash => Recheck::Same(p.validators),
                Some(p) => match text_of(p.body, &normalize(p.last), &p.kind) {
                    Some((text, found)) => Recheck::Changed(text, p.validators, found),
                    None => Recheck::Unreachable,
                },
                None => Recheck::Unreachable,
            },
        }
    }

    /// One page for a single request: the crawler's own fetch, so the SSRF, redirect (pinned to the same host), size and
    /// time limits apply, robots.txt is honoured, and a page that holds instructions for an agent is refused, as a crawl
    /// quarantines it. Links are not followed and nothing is stored here.
    pub fn read_page(&self, url: &Url) -> Result<PageRead, String> {
        let allow_loopback = is_loopback_host(url);
        if !validate_target(url, allow_loopback) {
            return Err("URL refused: only http(s) addresses without credentials, and no private or special addresses".into());
        }
        let pinned = pinned_host_for(url).map(|h| vec![h]);
        let agent = self.agent(allow_loopback);
        let rules = robots(agent, url, allow_loopback, pinned.as_deref())
            .map_err(|_| "robots.txt could not be read, so the page is not read".to_string())?;
        if rules.as_ref().is_some_and(|r| !r.allowed_url(url)) {
            return Err("robots.txt disallows this page".into());
        }
        let page = match fetch(
            agent,
            url,
            allow_loopback,
            pinned.as_deref(),
            rules.as_ref(),
        ) {
            Fetch::Page(page) => page,
            Fetch::SlowDown(_) => return Err("the site asked to slow down; try again later".into()),
            Fetch::Failed => {
                return Err(
                    "the page could not be read: refused, unreachable, too large, or not a page"
                        .into(),
                );
            }
        };
        let json = page.kind.contains("json");
        if !json && !is_indexable_content_type(&page.kind) {
            return Err(format!("not a text page (content type {:?})", page.kind));
        }
        let (text, _links, quarantine) = extract_page_text(&page.body, &page.last, &page.kind);
        if let Some(reason) = quarantine {
            return Err(format!(
                "quarantined ({reason}): the page holds instructions aimed at an agent, so it is not shown"
            ));
        }
        if text.trim().is_empty() {
            return Err("no readable text (the page may need JavaScript)".into());
        }
        Ok(PageRead { text, json })
    }

    /// Pages in scope that `known` (page keys, see `key_of`) lacks: `seeds` (links from changed pages) and the sitemap, then
    /// links of the new pages themselves, at most `room` of them, robots.txt honoured. Up to four requests at a time, one
    /// with a `Crawl-delay`. Also returns the keys of the pages fetched and found empty, for the caller to skip next time.
    pub fn find_new(
        &self,
        scope: &str,
        known: &HashSet<String>,
        seeds: Vec<Url>,
        room: usize,
    ) -> (Vec<Found>, Vec<String>) {
        let Ok(scope) = Url::parse(scope) else {
            return (Vec::new(), Vec::new());
        };
        // Nothing to add: the sitemap is not fetched for a request that cannot use it.
        if room == 0 {
            return (Vec::new(), Vec::new());
        }
        let allow_loopback = is_loopback_host(&scope);
        let pinned = pinned_host_for(&scope).map(|h| vec![h]);
        // robots.txt unreadable: RFC 9309 means disallow all, so not even the sitemap is fetched.
        let Ok(rules) = robots(
            self.agent(allow_loopback),
            &scope,
            allow_loopback,
            pinned.as_deref(),
        ) else {
            return (Vec::new(), Vec::new());
        };
        let delay = crawl_delay(rules.as_ref());
        let queue = seeds
            .into_iter()
            .chain(sitemap(
                self.agent(allow_loopback),
                &scope,
                allow_loopback,
                pinned.as_deref(),
                if delay.is_some() { 1 } else { PER_HOST },
                delay,
                Guard {
                    robots: rules.as_ref(),
                    scope: Some(&scope),
                },
            ))
            .collect();
        self.fetch_new_with_fallback(
            FetchPlan {
                scope: &scope,
                known,
                queue,
                room,
                expand: true,
                allow_loopback,
                robots: rules.as_ref(),
            },
            VecDeque::new,
        )
    }

    /// Fetch on miss: the (at most `cap`) pages most likely to answer `query` that `known` lacks, fetched live. Candidates are
    /// the pages of the objects the query names in the site's `objects.inv`, then sitemap pages whose path holds query terms.
    /// Nothing outside `scope` is requested, robots.txt is honoured, links on the fetched pages are not followed.
    pub fn fetch_on_miss(
        &self,
        scope: &str,
        query: &str,
        known: &HashSet<String>,
        cap: usize,
    ) -> Vec<Found> {
        let Ok(scope) = Url::parse(scope) else {
            return Vec::new();
        };
        let allow_loopback = is_loopback_host(&scope);
        let pinned = pinned_host_for(&scope).map(|h| vec![h]);
        let agent = self.agent(allow_loopback);
        if cap == 0 {
            return Vec::new();
        }
        let Ok(rules) = robots(agent, &scope, allow_loopback, pinned.as_deref()) else {
            return Vec::new();
        };
        let delay = crawl_delay(rules.as_ref());
        let guard = Guard {
            robots: rules.as_ref(),
            scope: Some(&scope),
        };
        let mut queue: VecDeque<Url> = VecDeque::new();
        let max_candidates = cap.saturating_mul(4);
        if let Some((objects, base)) =
            inventory(agent, &scope, allow_loopback, pinned.as_deref(), guard)
        {
            queue.extend(
                crate::miss::resolve(&objects, query, &base, usize::MAX)
                    .into_iter()
                    .filter(|u| {
                        let u = normalize(u.clone());
                        in_scope(&u, &scope, &None) && !known.contains(&page_key(&u))
                    })
                    .take(max_candidates),
            );
        }
        self.fetch_new_with_fallback(
            FetchPlan {
                scope: &scope,
                known,
                queue,
                room: cap,
                expand: false,
                allow_loopback,
                robots: rules.as_ref(),
            },
            || {
                crate::miss::rank_urls(
                    &sitemap(
                        agent,
                        &scope,
                        allow_loopback,
                        pinned.as_deref(),
                        if delay.is_some() { 1 } else { PER_HOST },
                        delay,
                        guard,
                    ),
                    query,
                    usize::MAX,
                )
                .into_iter()
                .filter(|u| {
                    let u = normalize(u.clone());
                    in_scope(&u, &scope, &None) && !known.contains(&page_key(&u))
                })
                .take(max_candidates)
                .collect()
            },
        )
        .0
    }

    /// Test entry to the fetch loop: reads robots.txt the way `find_new` does, then fetches `queue`.
    #[cfg(test)]
    pub(super) fn fetch_new(
        &self,
        scope: &Url,
        known: &HashSet<String>,
        queue: VecDeque<Url>,
        room: usize,
        expand: bool,
        allow_loopback: bool,
    ) -> (Vec<Found>, Vec<String>) {
        let pinned = pinned_host_for(scope).map(|h| vec![h]);
        let agent = self.agent(allow_loopback);
        let Ok(rules) = robots(agent, scope, allow_loopback, pinned.as_deref()) else {
            return (Vec::new(), Vec::new());
        };
        self.fetch_new_with_fallback(
            FetchPlan {
                scope,
                known,
                queue,
                room,
                expand,
                allow_loopback,
                robots: rules.as_ref(),
            },
            VecDeque::new,
        )
    }

    fn fetch_new_with_fallback<F>(
        &self,
        plan: FetchPlan<'_>,
        fallback: F,
    ) -> (Vec<Found>, Vec<String>)
    where
        F: FnOnce() -> VecDeque<Url>,
    {
        const REQUEST_MULTIPLIER: usize = 4;
        const MAX_CONSECUTIVE_SLOWDOWNS: usize = 3;
        const MAX_SLOWDOWNS: usize = 6;
        let FetchPlan {
            scope,
            known,
            mut queue,
            room,
            expand,
            allow_loopback,
            robots,
        } = plan;
        if room == 0 {
            return (Vec::new(), Vec::new());
        }
        let agent = self.agent(allow_loopback);
        let pinned = pinned_host_for(scope).map(|h| vec![h]);
        let robots_delay = crawl_delay(robots);
        // A Crawl-delay, even zero, or a first 429/503 means one request at a time.
        let mut width = if robots_delay.is_some() { 1 } else { PER_HOST };
        let delay = robots_delay.filter(|d| !d.is_zero());
        let max_requests = room.saturating_mul(REQUEST_MULTIPLIER);
        let mut seen: HashSet<String> = HashSet::new();
        let (mut out, mut empty) = (Vec::new(), Vec::new());
        let mut requests = 0usize;
        let mut slowed = 0usize;
        let mut consecutive_slowdowns = 0usize;
        let mut last_req_done: Option<std::time::Instant> = None;
        let mut fallback = Some(fallback);
        while out.len() < room && requests < max_requests {
            if queue.is_empty() {
                let Some(load_fallback) = fallback.take() else {
                    break;
                };
                queue = load_fallback();
                if queue.is_empty() {
                    break;
                }
            }
            // Never more in flight than there is room for, so no page is fetched that could not be kept.
            let limit = width.min(room - out.len()).min(max_requests - requests);
            let mut batch: Vec<(Url, String)> = Vec::with_capacity(limit);
            while batch.len() < limit {
                let Some(u) = queue.pop_front() else { break };
                let u = normalize(u);
                let key = page_key(&u);
                if in_scope(&u, scope, &None)
                    && !known.contains(&key)
                    && !seen.contains(&key)
                    && batch.iter().all(|(_, k)| *k != key)
                    && robots.is_none_or(|r| r.allowed_url(&u))
                {
                    batch.push((u, key));
                }
            }
            if batch.is_empty() {
                continue;
            }
            if let (Some(d), Some(prev)) = (delay, last_req_done) {
                let rem = d.saturating_sub(prev.elapsed());
                if !rem.is_zero() {
                    thread::sleep(rem);
                }
            }
            requests += batch.len();
            let results = fetch_batch(agent, &batch, allow_loopback, pinned.as_deref(), robots);
            last_req_done = Some(std::time::Instant::now());
            let mut retry = Vec::new();
            let mut wait = Duration::ZERO;
            // Results are applied in queue order, so the outcome matches one request at a time.
            for ((u, key), fetched) in batch.into_iter().zip(results) {
                // An earlier redirect of this batch already covered this page.
                if seen.contains(&key) {
                    continue;
                }
                let FetchedPage {
                    body,
                    last,
                    kind,
                    validators,
                } = match fetched {
                    Fetch::Page(p) => {
                        consecutive_slowdowns = 0;
                        seen.insert(key.clone());
                        *p
                    }
                    Fetch::SlowDown(w) => {
                        wait = wait.max(w);
                        retry.push(u);
                        continue;
                    }
                    Fetch::Failed => {
                        consecutive_slowdowns = 0;
                        seen.insert(key);
                        continue;
                    }
                };
                let last = normalize(last);
                let last_key = page_key(&last);
                if !in_scope(&last, scope, &None)
                    || (last_key != key && (known.contains(&last_key) || !seen.insert(last_key)))
                {
                    continue;
                }
                if let Some((text, found)) = text_of(body, &last, &kind) {
                    if expand {
                        queue.extend(found);
                    }
                    out.push(Found {
                        url: last,
                        text,
                        validators,
                    });
                } else {
                    empty.push(key);
                }
            }
            if retry.is_empty() {
                continue;
            }
            width = 1;
            slowed += 1;
            consecutive_slowdowns += 1;
            if consecutive_slowdowns >= MAX_CONSECUTIVE_SLOWDOWNS
                || slowed >= MAX_SLOWDOWNS
                || requests >= max_requests
            {
                break;
            }
            let backoff = wait
                .saturating_mul(1u32 << (consecutive_slowdowns - 1).min(4))
                .min(Duration::from_secs(60))
                .max(delay.unwrap_or(Duration::ZERO));
            thread::sleep(backoff);
            for u in retry.into_iter().rev() {
                queue.push_front(u);
            }
        }
        (out, empty)
    }
}

/// The key a page URL is compared by during discovery.
pub fn key_of(url: &str) -> Option<String> {
    Url::parse(url).ok().map(|u| page_key(&u))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn serve_robots(robots_body: String) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().expect("local addr").port();
        let handle = thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    continue;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                if first_line.starts_with("GET /robots.txt ") {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        robots_body.len(),
                        robots_body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else {
                    let _ = stream.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                }
                let _ = stream.flush();
                if first_line.starts_with("GET /robots.txt ") {
                    break;
                }
            }
        });
        (format!("http://127.0.0.1:{port}/docs/"), handle)
    }

    #[test]
    fn crawl_delay_clamps_unvalidated_robot_delay_and_rejects_invalid() {
        let mut robot = crate::robots::Robot::parse("FootnoteDocs", "User-agent: *\n");
        for (raw, expected) in [
            (1e30, Some(Duration::from_secs(60))),
            (86400.0, Some(Duration::from_secs(60))),
            (60.1, Some(Duration::from_secs(60))),
            (60.0, Some(Duration::from_secs(60))),
            (1.5, Some(Duration::from_secs_f32(1.5))),
            (0.0, Some(Duration::ZERO)),
            (f32::INFINITY, None),
            (f32::NEG_INFINITY, None),
            (f32::NAN, None),
            (-5.0, None),
        ] {
            robot.delay = Some(raw);
            let got = crawl_delay(Some(&robot));
            assert_eq!(got, expected, "raw delay={raw}");
            if let Some(d) = got {
                assert!(d <= Duration::from_secs(60));
            }
        }
    }

    #[test]
    fn find_new_and_fetch_on_miss_do_not_panic_on_huge_crawl_delay() {
        for raw in ["1e30", "86400", "inf", "nan", "-5", "1.5"] {
            let body = format!("User-agent: *\nCrawl-delay: {raw}\nDisallow: /\n");
            let (scope, handle) = serve_robots(body);
            let client = Client::default();
            let known = HashSet::new();
            let (found, empty) = client.find_new(&scope, &known, Vec::new(), 1);
            assert!(found.is_empty());
            assert!(empty.is_empty());
            let _ = handle.join();

            let body = format!("User-agent: *\nCrawl-delay: {raw}\nDisallow: /\n");
            let (scope, handle) = serve_robots(body);
            let miss = client.fetch_on_miss(&scope, "query", &known, 1);
            assert!(miss.is_empty());
            let _ = handle.join();
        }
    }
}
