use super::discovery::{Guard, inventory, robots, sitemap};
use super::html::extract_page_text;
use super::transport::{
    Fetch, FetchedPage, agent_for, call_validated, fetch, is_loopback_host, page, pinned_host_for,
};
use super::urls::{in_scope, normalize, page_key};
use super::{Duration, HashSet, OnceLock, Url, Validators, VecDeque, thread};

/// A page seen again: what `docs refresh` learns per known page.
#[non_exhaustive]
pub enum Recheck {
    /// Not modified (HTTP 304) or the same body; the validators may have been renewed.
    Same(Validators),
    /// A new body: its Markdown, validators, and the links on it.
    Changed(String, Validators, Vec<Url>),
    /// The site says the page no longer exists (404, 410).
    Gone,
    /// No answer worth acting on (network error, 429/503, not a page): keep what we have.
    Unreachable,
}

/// A page that was not in the index before.
pub struct Found {
    pub url: Url,
    pub text: String,
    pub validators: Validators,
}

/// The crawler's HTTP client for refreshes: conditional requests per page, then link and sitemap discovery of new pages.
pub struct Client {
    public: ureq::Agent,
    loopback: OnceLock<ureq::Agent>,
}

pub(super) struct FetchPlan<'a> {
    scope: &'a Url,
    known: &'a HashSet<String>,
    queue: VecDeque<Url>,
    room: usize,
    expand: bool,
    allow_loopback: bool,
}

impl Default for Client {
    fn default() -> Self {
        Client {
            public: agent_for(false),
            loopback: OnceLock::new(),
        }
    }
}

/// A fetched body as indexable text, with the links it holds; `None` for anything that is not a page or is quarantined.
pub(super) fn text_of(body: String, last: &Url, kind: &str) -> Option<(String, Vec<Url>)> {
    if !(kind.contains("html") || kind.contains("markdown") || kind.contains("text/plain")) {
        return None;
    }
    let (text, found, quarantine) = extract_page_text(&body, last, kind);
    if quarantine.is_some() {
        return None;
    }
    (text.trim().len() >= 50).then_some((text, found))
}

impl Client {
    fn agent(&self, allow_loopback: bool) -> &ureq::Agent {
        if allow_loopback {
            self.loopback.get_or_init(|| agent_for(true))
        } else {
            &self.public
        }
    }

    /// One conditional GET (`If-None-Match`, `If-Modified-Since`); a 200 whose body hashes the same is also `Same`.
    /// Cross-host redirects are refused (`Recheck::Unreachable`) so cached pages cannot be overwritten by another domain.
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
        let Ok((mut r, last)) = call_validated(
            self.agent(allow_loopback),
            &u,
            allow_loopback,
            Some(&pinned),
            v.etag.as_deref(),
            v.last_modified.as_deref(),
        ) else {
            return Recheck::Unreachable;
        };
        if pinned_host_for(&last).as_deref() != Some(pinned[0].as_str()) {
            return Recheck::Unreachable;
        }
        match r.status().as_u16() {
            304 => Recheck::Same(v.clone()),
            404 | 410 => Recheck::Gone,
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

    /// Pages in scope that `known` (page keys, see `key_of`) lacks: `seeds` (links from changed pages) and the sitemap, then
    /// links of the new pages themselves, at most `room` of them, robots.txt honoured. One request at a time. Also returns
    /// the keys of the pages fetched and found empty, for the caller to skip next time.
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
        let delay = rules
            .as_ref()
            .and_then(|r| r.delay)
            .map(Duration::from_secs_f32);
        let queue = seeds
            .into_iter()
            .chain(sitemap(
                self.agent(allow_loopback),
                &scope,
                allow_loopback,
                pinned.as_deref(),
                1,
                delay,
                Guard {
                    robots: rules.as_ref(),
                    scope: Some(&scope),
                },
            ))
            .collect();
        self.fetch_new(&scope, known, queue, room, true, allow_loopback)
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
        let delay = rules
            .as_ref()
            .and_then(|r| r.delay)
            .map(Duration::from_secs_f32);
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
            },
            || {
                crate::miss::rank_urls(
                    &sitemap(
                        agent,
                        &scope,
                        allow_loopback,
                        pinned.as_deref(),
                        1,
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

    pub(super) fn fetch_new(
        &self,
        scope: &Url,
        known: &HashSet<String>,
        queue: VecDeque<Url>,
        room: usize,
        expand: bool,
        allow_loopback: bool,
    ) -> (Vec<Found>, Vec<String>) {
        self.fetch_new_with_fallback(
            FetchPlan {
                scope,
                known,
                queue,
                room,
                expand,
                allow_loopback,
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
        } = plan;
        if room == 0 {
            return (Vec::new(), Vec::new());
        }
        let agent = self.agent(allow_loopback);
        let pinned = pinned_host_for(scope).map(|h| vec![h]);
        // robots.txt unreadable (429, 5xx, timeout): RFC 9309 means disallow all, so fetch nothing.
        let Ok(robots) = robots(agent, scope, allow_loopback, pinned.as_deref()) else {
            return (Vec::new(), Vec::new());
        };
        let delay = robots
            .as_ref()
            .and_then(|r| r.delay)
            .map(|d| Duration::from_secs_f32(d.clamp(0.0, 60.0)))
            .filter(|d| !d.is_zero());
        let max_requests = room.saturating_mul(REQUEST_MULTIPLIER);
        let mut seen: HashSet<String> = known.clone();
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
            }
            let Some(u) = queue.pop_front() else { break };
            let u = normalize(u);
            let key = page_key(&u);
            if !in_scope(&u, scope, &None)
                || !seen.insert(key.clone())
                || robots.as_ref().is_some_and(|r| !r.allowed_url(&u))
            {
                continue;
            }
            if let (Some(d), Some(prev)) = (delay, last_req_done) {
                let rem = d.saturating_sub(prev.elapsed());
                if !rem.is_zero() {
                    thread::sleep(rem);
                }
            }
            requests += 1;
            let fetched = fetch(agent, &u, allow_loopback, pinned.as_deref());
            last_req_done = Some(std::time::Instant::now());
            let FetchedPage {
                body,
                last,
                kind,
                validators,
            } = match fetched {
                Fetch::Page(p) => {
                    consecutive_slowdowns = 0;
                    *p
                }
                Fetch::SlowDown(w) => {
                    slowed += 1;
                    consecutive_slowdowns += 1;
                    if consecutive_slowdowns >= MAX_CONSECUTIVE_SLOWDOWNS
                        || slowed >= MAX_SLOWDOWNS
                        || requests >= max_requests
                    {
                        break;
                    }
                    let backoff = w
                        .saturating_mul(1u32 << (consecutive_slowdowns - 1).min(4))
                        .min(Duration::from_secs(60))
                        .max(delay.unwrap_or(Duration::ZERO));
                    thread::sleep(backoff);
                    seen.remove(&key);
                    queue.push_front(u);
                    continue;
                }
                Fetch::Failed => {
                    consecutive_slowdowns = 0;
                    continue;
                }
            };
            let last = normalize(last);
            let last_key = page_key(&last);
            if !in_scope(&last, scope, &None) || (last_key != key && !seen.insert(last_key)) {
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
        (out, empty)
    }
}

/// The key a page URL is compared by during discovery.
pub fn key_of(url: &str) -> Option<String> {
    Url::parse(url).ok().map(|u| page_key(&u))
}
