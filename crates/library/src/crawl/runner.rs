use super::client::crawl_delay;
use super::discovery::{
    Guard, SeedDiscovery, SeedLimits, UrlFlags, discover_seeds, robots, write_crawl_manifests,
};
use super::html::extract_page_text;
use super::transport::{
    Fetch, FetchedPage, agent_for, allows_redirect, call_validated_hops, fetch, has_enough_text,
    host_matches, is_indexable_content_type, is_loopback_host, page, pinned_host_for,
    validate_target,
};
use super::urls::{in_scope, next_url, normalize, page_key, page_url, redirect_scope, same_origin};
use super::{
    BTreeMap, Context, Duration, HashMap, HashSet, MAX_CONCURRENCY, Mutex, Options, Path,
    QuarantinedPage, Result, Url, Validators, Value, VecDeque, bail, fs, json, mpsc, thread,
};

/// Maximum requests attempted for a single URL when the site responds with 429, 503, or timeout.
const MAX_URL_RETRIES: usize = 3;
/// Maximum consecutive slowdown pauses with no clean response before stopping the crawl.
const MAX_CONSECUTIVE_SLOWDOWNS: u32 = 6;

pub(super) struct CrawlTask {
    pub(super) seq: u64,
    pub(super) url: Url,
    pub(super) prefetched: Option<FetchedPage>,
}

pub(super) struct ProcessedPage {
    pub(super) last: Url,
    pub(super) validators: Validators,
    pub(super) text: String,
    pub(super) discovered_links: Vec<Url>,
    pub(super) quarantine: Option<&'static str>,
}

pub(super) enum WorkerOutcome {
    Processed(Box<ProcessedPage>),
    /// Redirected out of scope or non-indexable content type.
    Ignored,
    SlowDown(Duration),
    /// Fetch failed or page processing panicked.
    Failed,
}

pub(super) struct WorkerResult {
    pub(super) seq: u64,
    pub(super) url: Url,
    pub(super) outcome: WorkerOutcome,
}

pub(super) fn is_likely_usable(outcome: &WorkerOutcome) -> bool {
    matches!(
        outcome,
        WorkerOutcome::Processed(item)
            if item.quarantine.is_none() && has_enough_text(&item.text)
    )
}

pub(super) fn process_page(page: FetchedPage) -> ProcessedPage {
    let (text, discovered_links, quarantine) =
        extract_page_text(&page.body, &page.last, &page.kind);
    ProcessedPage {
        last: page.last,
        validators: page.validators,
        text,
        discovered_links,
        quarantine,
    }
}

pub(super) fn execute_isolated<T, F>(f: F) -> Option<T>
where
    F: FnOnce() -> T + std::panic::UnwindSafe,
{
    std::panic::catch_unwind(f).ok()
}

pub(super) fn fetch_and_process(
    agent: &ureq::Agent,
    url: &Url,
    start: &Url,
    exclude: &Option<regex::Regex>,
    allow_loopback: bool,
    pinned_ref: Option<&[String]>,
    robots: Option<&crate::robots::Robot>,
) -> WorkerOutcome {
    match fetch(agent, url, allow_loopback, pinned_ref, robots) {
        Fetch::Page(page) => process_fetched_page(*page, url, start, exclude),
        Fetch::SlowDown(w) => WorkerOutcome::SlowDown(w),
        Fetch::Failed => WorkerOutcome::Failed,
    }
}

/// May panic on a hostile page: the workers run it inside [`execute_isolated`].
pub(super) fn process_fetched_page(
    mut page: FetchedPage,
    url: &Url,
    start: &Url,
    exclude: &Option<regex::Regex>,
) -> WorkerOutcome {
    page.last = normalize(page.last);
    if page.last != *url && !in_scope(&page.last, start, exclude) {
        return WorkerOutcome::Ignored;
    }
    if !is_indexable_content_type(&page.kind) {
        return WorkerOutcome::Ignored;
    }
    WorkerOutcome::Processed(Box::new(process_page(page)))
}

/// Everything `crawl` settles before the first worker starts.
struct Prepared {
    start: Url,
    agent: ureq::Agent,
    allow_loopback: bool,
    pinned: Option<Vec<String>>,
    robots: Option<crate::robots::Robot>,
    delay: Option<Duration>,
    level: usize,
    seeds: SeedDiscovery,
    initial_page: Option<FetchedPage>,
}

fn handle_start_error(start: &Url, err: ureq::Error) -> Result<()> {
    match err {
        ureq::Error::StatusCode(403) => {
            bail!("refusing cross-host or disallowed redirect from {start}");
        }
        ureq::Error::HostNotFound => {
            bail!("refusing to crawl host resolving to private or unresolvable address: {start}");
        }
        _ => Ok(()),
    }
}

fn refresh_loopback_policy(
    start: &Url,
    prev_allow_loopback: bool,
    agent: ureq::Agent,
) -> (bool, ureq::Agent) {
    let allow_loopback = is_loopback_host(start);
    let agent = if allow_loopback == prev_allow_loopback {
        agent
    } else {
        agent_for(allow_loopback)
    };
    (allow_loopback, agent)
}

/// Validate the start URL and host pinning, read robots.txt, fetch the start page if allowed, and discover the seeds.
fn prepare(out: &Path, o: &Options) -> Result<Prepared> {
    let raw_start = Url::parse(o.start).context("start URL")?;
    if !matches!(raw_start.scheme(), "http" | "https") {
        bail!("only http and https URLs can be crawled");
    }
    let allow_loopback = is_loopback_host(&raw_start);
    if !validate_target(&raw_start, allow_loopback) {
        bail!("refusing to crawl private, link-local, or loopback address: {raw_start}");
    }
    let start = normalize(raw_start);
    let pinned: Option<Vec<String>> = if let Some(hosts) = &o.allowed_hosts {
        Some(hosts.clone())
    } else if o.pin_host {
        pinned_host_for(&start).map(|h| vec![h])
    } else {
        None
    };
    if let Some(hosts) = &pinned
        && !hosts.iter().any(|h| host_matches(&start, h))
    {
        bail!("refusing to crawl host outside allowlist: {start}");
    }
    footnote_core::no_links(out)?;
    fs::create_dir_all(out)?;
    let fetch_robots = |agent: &ureq::Agent, site: &Url, allow_loopback: bool| match robots(
        agent,
        site,
        allow_loopback,
        pinned.as_deref(),
    ) {
        Ok(rules) => Ok(rules),
        Err(why) if why.starts_with("refusing ") => bail!("{why}"),
        Err(why) => bail!(
            "robots.txt of {site} could not be read ({why}); refusing to crawl without it, try again later"
        ),
    };
    let initial_start = start;
    let mut allow_loopback = allow_loopback;
    let mut agent = agent_for(allow_loopback);
    let mut robots = fetch_robots(&agent, &initial_start, allow_loopback)?;
    let mut landing = None; // the page the start URL redirected to: it may sit outside a folder that has no page of its own
    let mut initial_page = None;
    let start = if (Guard {
        robots: robots.as_ref(),
        scope: None,
    })
    .allows_fetch(&initial_start)
    {
        // The last origin a hop moved to, with its robots.txt.
        let mut moved: Option<(Url, Option<crate::robots::Robot>)> = None;
        let mut blocked = None; // the hop robots.txt disallows
        let mut unreadable = None;
        let answer = call_validated_hops(
            &agent,
            &initial_start,
            allow_loopback,
            pinned.as_deref(),
            None,
            None,
            &mut |hop| {
                let site = moved.as_ref().map_or(&initial_start, |(site, _)| site);
                if !same_origin(hop, site) {
                    let (loopback, hop_agent) =
                        refresh_loopback_policy(hop, allow_loopback, agent.clone());
                    match fetch_robots(&hop_agent, hop, loopback) {
                        Ok(rules) => moved = Some((hop.clone(), rules)),
                        Err(why) => {
                            unreadable = Some(why);
                            return false;
                        }
                    }
                }
                let rules = moved
                    .as_ref()
                    .map_or(robots.as_ref(), |(_, rules)| rules.as_ref());
                let allowed = allows_redirect(rules, hop);
                if !allowed {
                    blocked = Some(hop.clone());
                }
                allowed
            },
        );
        if let Some(why) = unreadable {
            return Err(why);
        }
        let landed = match (answer, blocked) {
            (_, Some(hop)) => Ok((None, hop)),
            (Ok((r, last)), None) => Ok((Some(r), last)),
            (Err(err), None) => Err(err),
        };
        match landed {
            Ok((answer, last)) => {
                let norm_last = normalize(last.clone());
                let scope = redirect_scope(&initial_start, &norm_last);
                let cross_origin = !same_origin(&norm_last, &initial_start);
                if cross_origin {
                    (allow_loopback, agent) =
                        refresh_loopback_policy(&scope, allow_loopback, agent);
                }
                if let Some((_, rules)) = moved {
                    robots = rules;
                }
                match answer {
                    Some(mut r) => match page(&mut r, &last) {
                        Some(mut fetched) => {
                            fetched.last = norm_last.clone();
                            landing = Some(norm_last);
                            initial_page = Some(fetched);
                            scope
                        }
                        None if cross_origin => scope,
                        None => initial_start,
                    },
                    None => scope,
                }
            }
            Err(err) => {
                handle_start_error(&initial_start, err)?;
                initial_start
            }
        }
    } else {
        initial_start
    };
    // Once `start` settles (including any initial "site moved" redirect), pin discovery and page fetches to it.
    let pinned = pinned.or_else(|| pinned_host_for(&start).map(|h| vec![h]));
    // robots.txt Crawl-delay means one request at a time with that pause between them.
    let delay = crawl_delay(robots.as_ref());
    let level = if delay.is_some() {
        1
    } else {
        o.concurrency.clamp(1, MAX_CONCURRENCY)
    };
    let seeds = discover_seeds(
        &agent,
        &start,
        landing,
        allow_loopback,
        pinned.as_deref(),
        SeedLimits {
            delay,
            concurrency: level,
            max_pages: o.max_pages,
        },
        robots.as_ref(),
    );
    Ok(Prepared {
        start,
        agent,
        allow_loopback,
        pinned,
        robots,
        delay,
        level,
        seeds,
        initial_page,
    })
}

/// What one committed result means for the pool.
struct Commit {
    /// The request did not meet resistance, so the concurrency level may ramp up.
    clean: bool,
    /// `max_pages` pages are saved: stop committing and dispatching.
    full: bool,
}

/// The mutable state of a crawl: the URL queues and flags, the counters and what goes into the manifests.
struct CrawlState<'a> {
    start: &'a Url,
    exclude: &'a Option<regex::Regex>,
    max_pages: usize,
    queue: VecDeque<Url>,
    linked: VecDeque<Url>, // links found on fetched pages
    turn: usize,
    flags: UrlFlags,
    written: HashSet<String>, // page keys already saved (llms.txt `.md` first, then HTML)
    prefetched: Option<FetchedPage>, // the start page, fetched once to find where the start URL leads
    pages: usize,
    bytes: u64,
    skipped: usize,
    empty_pages: usize,
    slowed: usize,
    slowed_per_url: HashMap<String, usize>,
    retries_exhausted: usize,
    ended_early_by_slowdown: bool,
    urls: serde_json::Map<String, Value>,
    meta: serde_json::Map<String, Value>, // file -> fetched URL, provenance, and validators, for `docs refresh`
    quarantined: Vec<QuarantinedPage>,
}

impl<'a> CrawlState<'a> {
    fn new(
        start: &'a Url,
        o: &'a Options,
        seeds: Vec<Url>,
        quarantined: Vec<QuarantinedPage>,
        prefetched: Option<FetchedPage>,
    ) -> Self {
        let mut flags = UrlFlags::default();
        let mut queue = VecDeque::new();
        for u in seeds {
            if in_scope(&u, start, &o.exclude) && flags.mark_seen(u.as_str()) {
                queue.push_back(u);
            }
        }
        Self {
            start,
            exclude: &o.exclude,
            max_pages: o.max_pages,
            queue,
            linked: VecDeque::new(),
            turn: 0,
            flags,
            written: HashSet::new(),
            prefetched,
            pages: 0,
            bytes: 0,
            skipped: 0,
            empty_pages: 0,
            slowed: 0,
            slowed_per_url: HashMap::new(),
            retries_exhausted: 0,
            ended_early_by_slowdown: false,
            urls: serde_json::Map::new(),
            meta: serde_json::Map::new(),
            quarantined,
        }
    }

    fn has_queued(&self) -> bool {
        !(self.queue.is_empty() && self.linked.is_empty())
    }

    /// The next URL to fetch, with the start page when it is that URL; robots.txt and already-taken URLs are skipped.
    fn next_task(&mut self, allowed: &dyn Fn(&Url) -> bool) -> Option<(Url, Option<FetchedPage>)> {
        loop {
            let u = next_url(&mut self.queue, &mut self.linked, &mut self.turn)?;
            if !self.flags.mark_taken(u.as_str()) {
                continue;
            }
            if !allowed(&u) {
                self.skipped += 1;
                continue;
            }
            let prefetched = self.prefetched.take_if(|page| page.last == u);
            return Some((u, prefetched));
        }
    }

    /// Account for one result, in dispatch order: counters, queues, the saved page and its manifest entries.
    fn commit(
        &mut self,
        res: WorkerResult,
        out: &Path,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<Commit> {
        let mut clean = true;
        match res.outcome {
            WorkerOutcome::SlowDown(_) => {
                clean = false;
                self.slowed += 1;
                let tries = self
                    .slowed_per_url
                    .entry(res.url.as_str().to_string())
                    .or_default();
                *tries += 1;
                if *tries >= MAX_URL_RETRIES {
                    self.skipped += 1;
                    self.retries_exhausted += 1;
                } else {
                    self.flags.clear_taken(res.url.as_str());
                    self.queue.push_back(res.url); // asked again after other queued URLs
                }
            }
            WorkerOutcome::Failed => self.skipped += 1,
            WorkerOutcome::Ignored => {}
            WorkerOutcome::Processed(item) => self.commit_page(&res.url, *item, out, progress)?,
        }
        Ok(Commit {
            clean,
            full: self.pages >= self.max_pages,
        })
    }

    fn commit_page(
        &mut self,
        url: &Url,
        item: ProcessedPage,
        out: &Path,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<()> {
        if item.last != *url && !self.flags.mark_seen(item.last.as_str()) {
            return Ok(()); // a redirect to a page already taken
        }
        if let Some(reason) = item.quarantine {
            self.quarantined
                .push(QuarantinedPage::new(&item.last, item.validators, reason));
            self.skipped += 1;
            return Ok(());
        }
        for l in item.discovered_links {
            // a link to a page the sitemap lists is queued again, so it is fetched early
            if in_scope(&l, self.start, self.exclude)
                && !self.flags.is_taken(l.as_str())
                && self.flags.mark_linked_and_seen(l.as_str())
            {
                self.linked.push_back(l);
            }
        }
        if !has_enough_text(&item.text) {
            self.skipped += 1;
            self.empty_pages += 1;
            return Ok(());
        }
        if !self.written.insert(page_key(&item.last)) {
            return Ok(()); // the same page in another form (Markdown and HTML both listed)
        }
        self.pages += 1;
        self.bytes += item.text.len() as u64;
        let file = format!("{}.md", self.pages);
        let page_path = out.join(&file);
        footnote_core::no_links(&page_path)?;
        fs::write(&page_path, &item.text)?;
        self.meta.insert(
            file.clone(),
            json!({
                "url": item.last.as_str(),
                "sha256": item.validators.hash,
                "fetched_at": item.validators.fetched_at,
                "validators": item.validators,
            }),
        );
        self.urls.insert(file, json!(page_url(&item.last)));
        progress(self.pages as u64, self.bytes);
        Ok(())
    }

    fn report(
        &self,
        out: &Path,
        robots_txt: bool,
        seeds: (usize, usize),
        concurrency: usize,
    ) -> Value {
        let mut out_val = json!({"pages": self.pages, "bytes": self.bytes, "skipped": self.skipped, "empty_pages": self.empty_pages,
            "quarantined": self.quarantined.len(), "quarantined_pages": self.quarantined, "queued_left": self.queue.len() + self.linked.len(),
            "discovered": {"llms_txt": seeds.0, "sitemap": seeds.1}, "out": out, "robots_txt": robots_txt,
            "concurrency": concurrency, "slowed_down": self.slowed});
        if self.pages == 0 && self.empty_pages > 0 {
            let n = self.empty_pages;
            let unit = if n == 1 { "page" } else { "pages" };
            out_val["warning"] =
                json!(format!("{n} {unit}, no text: the site may need JavaScript"));
        } else if self.ended_early_by_slowdown {
            out_val["warning"] = json!(format!(
                "crawl ended early after {} slowed responses (HTTP 429/503 or timeouts); {} pages saved",
                self.slowed, self.pages
            ));
        } else if self.retries_exhausted > 0 {
            let n = self.retries_exhausted;
            let unit = if n == 1 { "page" } else { "pages" };
            out_val["warning"] = json!(format!(
                "{n} {unit} skipped after {MAX_URL_RETRIES} failed attempts (HTTP 429/503 or timeouts)"
            ));
        }
        out_val
    }
}

/// Concurrency level of the pool: ramps up while the site answers, halves after a 429/503/timeout.
struct Pacer {
    level: usize,
    clean_since_ramp: usize,
    draining_wait: Option<Duration>,
    delay: Option<Duration>,
    consecutive_slowdowns: u32,
}

impl Pacer {
    fn note_clean(&mut self) {
        self.consecutive_slowdowns = 0;
        if self.draining_wait.is_none() && self.delay.is_none() {
            self.clean_since_ramp += 1;
            if self.clean_since_ramp >= self.level {
                self.level = (self.level + 1).min(MAX_CONCURRENCY);
                self.clean_since_ramp = 0;
            }
        }
    }

    fn slow_down(&mut self, wait: Duration) {
        self.draining_wait = Some(self.draining_wait.map_or(wait, |cur| cur.max(wait)));
    }

    fn next_pause(&mut self, wait: Duration) -> Duration {
        let factor = 1u32 << self.consecutive_slowdowns.min(6);
        self.consecutive_slowdowns = self.consecutive_slowdowns.saturating_add(1);
        let backed_off = wait.saturating_mul(factor).min(Duration::from_secs(60));
        self.delay.map_or(backed_off, |d| backed_off.max(d))
    }

    /// Nothing is in flight: after a slowdown halve the level and wait, otherwise honour the crawl delay.
    /// Returns `true` when consecutive slowdown pauses hit [`MAX_CONSECUTIVE_SLOWDOWNS`] without a clean response.
    fn pause_when_idle(&mut self, more_queued: bool) -> bool {
        if let Some(w) = self.draining_wait.take() {
            self.level = (self.level / 2).max(1);
            self.clean_since_ramp = 0;
            let pause = self.next_pause(w);
            if self.consecutive_slowdowns >= MAX_CONSECUTIVE_SLOWDOWNS {
                return true;
            }
            if more_queued {
                thread::sleep(pause);
            }
        } else if let Some(d) = self.delay
            && more_queued
        {
            thread::sleep(d);
        }
        false
    }
}

/// What the worker threads share: the HTTP agent and the rules a fetched page is checked against.
#[derive(Clone, Copy)]
struct Pool<'a> {
    agent: &'a ureq::Agent,
    start: &'a Url,
    exclude: &'a Option<regex::Regex>,
    allow_loopback: bool,
    pinned: Option<&'a [String]>,
    robots: Option<&'a crate::robots::Robot>,
    workers: usize,
}

/// Start the worker threads. They take tasks from `task_rx` until it closes and send results to the returned receiver.
fn spawn_workers<'scope, 'env>(
    scope: &'scope thread::Scope<'scope, 'env>,
    pool: Pool<'env>,
    task_rx: &'env Mutex<mpsc::Receiver<CrawlTask>>,
) -> mpsc::Receiver<WorkerResult> {
    let (res_tx, res_rx) = mpsc::channel::<WorkerResult>();
    for _ in 0..pool.workers {
        let res_tx = res_tx.clone();
        scope.spawn(move || {
            loop {
                let next = match task_rx.lock() {
                    Ok(rx) => rx.recv(),
                    Err(_) => break,
                };
                let Ok(task) = next else {
                    break;
                };
                let outcome = execute_isolated(std::panic::AssertUnwindSafe(|| {
                    if let Some(page) = task.prefetched {
                        process_fetched_page(page, &task.url, pool.start, pool.exclude)
                    } else {
                        fetch_and_process(
                            pool.agent,
                            &task.url,
                            pool.start,
                            pool.exclude,
                            pool.allow_loopback,
                            pool.pinned,
                            pool.robots,
                        )
                    }
                }))
                .unwrap_or(WorkerOutcome::Failed);
                if res_tx
                    .send(WorkerResult {
                        seq: task.seq,
                        url: task.url,
                        outcome,
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
    }
    res_rx
}

/// Dispatch URLs to the workers and commit their results in dispatch order until the budget is spent or the queues run dry.
fn run_pool(
    pool: Pool,
    allowed: &dyn Fn(&Url) -> bool,
    pacer: &mut Pacer,
    state: &mut CrawlState,
    out: &Path,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<()> {
    const MAX_REORDER_BUFFER: usize = MAX_CONCURRENCY * 8;
    const REQUEST_MULTIPLIER: usize = 4;
    let max_requests = state.max_pages.saturating_mul(REQUEST_MULTIPLIER);
    let (task_tx, task_rx) = mpsc::channel::<CrawlTask>();
    let task_rx = Mutex::new(task_rx);
    thread::scope(|scope| {
        // Owned inside the scope closure so every exit path drops it before workers are joined.
        let task_tx = task_tx;
        let res_rx = spawn_workers(scope, pool, &task_rx);
        let mut in_flight = 0usize;
        let mut requests = 0usize;
        let mut next_seq = 0u64;
        let mut next_commit_seq = 0u64;
        let mut ready: BTreeMap<u64, WorkerResult> = BTreeMap::new();
        let mut ready_usable = 0usize;
        if let Some(delay) = pacer.delay {
            thread::sleep(delay);
        }
        loop {
            if state.pages >= state.max_pages {
                break;
            }
            while pacer.draining_wait.is_none()
                && in_flight < pacer.level
                && state.pages + ready_usable + in_flight < state.max_pages
                && requests < max_requests
                && ready.len() < MAX_REORDER_BUFFER
            {
                let Some((url, prefetched)) = state.next_task(allowed) else {
                    break;
                };
                if prefetched.is_none() {
                    requests += 1;
                }
                let seq = next_seq;
                next_seq += 1;
                if task_tx
                    .send(CrawlTask {
                        seq,
                        url,
                        prefetched,
                    })
                    .is_err()
                {
                    break;
                }
                in_flight += 1;
            }
            if in_flight == 0 {
                break;
            }
            let Ok(res) = res_rx.recv() else {
                break;
            };
            in_flight -= 1;
            if let WorkerOutcome::SlowDown(w) = res.outcome {
                pacer.slow_down(w);
            }
            if is_likely_usable(&res.outcome) {
                ready_usable += 1;
            }
            ready.insert(res.seq, res);

            while let Some(res) = ready.remove(&next_commit_seq) {
                next_commit_seq += 1;
                if is_likely_usable(&res.outcome) {
                    ready_usable = ready_usable.saturating_sub(1);
                }
                let commit = state.commit(res, out, progress)?;
                if commit.clean {
                    pacer.note_clean();
                }
                if commit.full {
                    break;
                }
            }

            if state.slowed > 50 && state.pages == 0 {
                bail!("the site keeps refusing requests (HTTP 429/503 or timeouts)");
            }
            if state.slowed > 500 {
                state.ended_early_by_slowdown = true;
                break;
            }
            if state.pages >= state.max_pages {
                break;
            }
            if in_flight == 0 {
                if requests >= max_requests {
                    break;
                }
                if pacer.pause_when_idle(state.has_queued()) {
                    state.ended_early_by_slowdown = true;
                    if state.pages == 0 {
                        bail!("the site keeps refusing requests (HTTP 429/503 or timeouts)");
                    }
                    break;
                }
            }
        }
        if state.pages == 0
            && state.slowed > 0
            && state.empty_pages == 0
            && state.quarantined.is_empty()
        {
            bail!("the site keeps refusing requests (HTTP 429/503 or timeouts)");
        }
        Ok(())
    })
}

pub fn crawl(out: &Path, o: &Options, progress: &mut dyn FnMut(u64, u64)) -> Result<Value> {
    let Prepared {
        start,
        agent,
        allow_loopback,
        pinned,
        robots,
        delay,
        level,
        seeds,
        initial_page,
    } = prepare(out, o)?;
    let SeedDiscovery {
        seeds,
        via_llms,
        via_sitemap,
        quarantined,
    } = seeds;
    let mut state = CrawlState::new(&start, o, seeds, quarantined, initial_page);
    let mut pacer = Pacer {
        level,
        clean_since_ramp: 0,
        draining_wait: None,
        delay,
        consecutive_slowdowns: 0,
    };
    if o.max_pages > 0 {
        let pool = Pool {
            agent: &agent,
            start: &start,
            exclude: &o.exclude,
            allow_loopback,
            pinned: pinned.as_deref(),
            robots: robots.as_ref(),
            workers: if delay.is_some() {
                1
            } else {
                MAX_CONCURRENCY.min(o.max_pages.max(1))
            },
        };
        let allowed = |u: &Url| robots.as_ref().is_none_or(|r| r.allowed_url(u));
        run_pool(pool, &allowed, &mut pacer, &mut state, out, progress)?;
    }
    let (urls, meta, quarantined) = (&state.urls, &state.meta, &state.quarantined);
    write_crawl_manifests(out, &start, o.max_pages, urls, meta, quarantined)?;
    Ok(state.report(out, robots.is_some(), (via_llms, via_sitemap), pacer.level))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "A page with enough main content to be kept as a document.";

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    fn page_result(
        from: &str,
        last: &str,
        text: &str,
        quarantine: Option<&'static str>,
    ) -> WorkerResult {
        WorkerResult {
            seq: 0,
            url: url(from),
            outcome: WorkerOutcome::Processed(Box::new(ProcessedPage {
                last: url(last),
                validators: Validators::default(),
                text: text.to_string(),
                discovered_links: Vec::new(),
                quarantine,
            })),
        }
    }

    fn commit(state: &mut CrawlState, res: WorkerResult, out: &Path) -> Commit {
        state.commit(res, out, &mut |_, _| {}).unwrap()
    }

    fn with_state(max_pages: usize, f: impl FnOnce(&mut CrawlState, &Path)) {
        let start = url("https://docs.test/");
        let o = Options {
            start: start.as_str(),
            max_pages,
            exclude: None,
            concurrency: 1,
            pin_host: false,
            allowed_hosts: None,
        };
        let mut state = CrawlState::new(&start, &o, Vec::new(), Vec::new(), None);
        let dir = tempfile::tempdir().unwrap();
        f(&mut state, dir.path());
    }

    #[test]
    fn commit_saves_a_page_and_stops_at_the_budget() {
        with_state(1, |state, out| {
            let res = page_result("https://docs.test/a", "https://docs.test/a", TEXT, None);
            let c = commit(state, res, out);
            assert!(c.clean && c.full);
            assert_eq!((state.pages, state.bytes), (1, TEXT.len() as u64));
            assert_eq!(fs::read_to_string(out.join("1.md")).unwrap(), TEXT);
            assert_eq!(state.urls["1.md"], "https://docs.test/a");
        });
    }

    #[test]
    fn commit_counts_an_empty_page_as_skipped() {
        with_state(5, |state, out| {
            let res = page_result("https://docs.test/a", "https://docs.test/a", "tiny", None);
            let c = commit(state, res, out);
            assert!(c.clean && !c.full);
            assert_eq!((state.pages, state.skipped, state.empty_pages), (0, 1, 1));
            assert!(!out.join("1.md").exists());
        });
    }

    #[test]
    fn commit_quarantines_a_flagged_page() {
        with_state(5, |state, out| {
            let res = page_result(
                "https://docs.test/a",
                "https://docs.test/a",
                TEXT,
                Some("override"),
            );
            commit(state, res, out);
            assert_eq!(
                (state.pages, state.skipped, state.quarantined.len()),
                (0, 1, 1)
            );
            assert_eq!(state.quarantined[0].reason, "override");
            assert_eq!(state.quarantined[0].url, "https://docs.test/a");
        });
    }

    #[test]
    fn commit_drops_a_redirect_to_a_seen_page() {
        with_state(5, |state, out| {
            assert!(state.flags.mark_seen("https://docs.test/b"));
            let res = page_result("https://docs.test/a", "https://docs.test/b", TEXT, None);
            let c = commit(state, res, out);
            assert!(c.clean);
            assert_eq!((state.pages, state.skipped), (0, 0));
            assert!(state.urls.is_empty());
        });
    }

    #[test]
    fn commit_drops_a_duplicate_page_key() {
        with_state(5, |state, out| {
            let first = page_result("https://docs.test/a", "https://docs.test/a", TEXT, None);
            let again = page_result(
                "https://docs.test/a.md",
                "https://docs.test/a.md",
                TEXT,
                None,
            );
            commit(state, first, out);
            commit(state, again, out);
            assert_eq!(state.pages, 1);
            assert_eq!(state.urls.len(), 1);
            assert!(!out.join("2.md").exists());
        });
    }

    #[test]
    fn commit_requeues_a_slowed_url_at_back_and_skips_after_three_attempts() {
        with_state(5, |state, out| {
            let bad = url("https://docs.test/a");
            let good = url("https://docs.test/b");
            state.queue.push_back(good.clone());
            assert!(state.flags.mark_taken(bad.as_str()));

            // 1st slowdown -> pushed to back behind `good`
            let c1 = commit(
                state,
                WorkerResult {
                    seq: 0,
                    url: bad.clone(),
                    outcome: WorkerOutcome::SlowDown(Duration::from_secs(1)),
                },
                out,
            );
            assert!(!c1.clean && !c1.full);
            assert_eq!(state.slowed, 1);
            assert_eq!(state.skipped, 0);
            assert_eq!(state.queue.front(), Some(&good));
            assert_eq!(state.queue.back(), Some(&bad));
            assert!(!state.flags.is_taken(bad.as_str()));

            // 2nd slowdown -> still retried at back
            assert!(state.flags.mark_taken(bad.as_str()));
            commit(
                state,
                WorkerResult {
                    seq: 1,
                    url: bad.clone(),
                    outcome: WorkerOutcome::SlowDown(Duration::from_secs(1)),
                },
                out,
            );
            assert_eq!(state.slowed, 2);
            assert_eq!(state.skipped, 0);
            assert!(!state.flags.is_taken(bad.as_str()));

            // 3rd slowdown -> marked skipped, not re-queued
            state.queue.clear();
            assert!(state.flags.mark_taken(bad.as_str()));
            commit(
                state,
                WorkerResult {
                    seq: 2,
                    url: bad.clone(),
                    outcome: WorkerOutcome::SlowDown(Duration::from_secs(1)),
                },
                out,
            );
            assert_eq!(state.slowed, 3);
            assert_eq!(state.skipped, 1);
            assert_eq!(state.retries_exhausted, 1);
            assert!(state.queue.is_empty());
            assert!(state.flags.is_taken(bad.as_str()));

            let report = state.report(out, false, (0, 0), 1);
            assert!(
                report["warning"].as_str().unwrap_or("").contains("skipped"),
                "expected partial crawl warning: {report}"
            );
        });
    }

    #[test]
    fn pacer_doubles_wait_up_to_sixty_seconds_and_resets_on_clean() {
        let mut pacer = Pacer {
            level: 4,
            clean_since_ramp: 0,
            draining_wait: None,
            delay: None,
            consecutive_slowdowns: 0,
        };
        let base = Duration::from_secs(2);
        assert_eq!(pacer.next_pause(base), Duration::from_secs(2));
        assert_eq!(pacer.next_pause(base), Duration::from_secs(4));
        assert_eq!(pacer.next_pause(base), Duration::from_secs(8));
        assert_eq!(pacer.next_pause(base), Duration::from_secs(16));
        assert_eq!(pacer.next_pause(base), Duration::from_secs(32));
        assert_eq!(pacer.next_pause(base), Duration::from_secs(60));
        assert_eq!(pacer.next_pause(base), Duration::from_secs(60));
        pacer.note_clean();
        assert_eq!(pacer.next_pause(base), Duration::from_secs(2));
    }

    fn spawn_http_fixture(
        handler: impl Fn(&str) -> (&'static str, &'static str, String) + Send + Sync + 'static,
    ) -> (u16, std::sync::Arc<Mutex<Vec<String>>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = std::sync::Arc::new(Mutex::new(Vec::new()));
        let seen_srv = seen.clone();
        let handler = std::sync::Arc::new(handler);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let seen_srv = seen_srv.clone();
                let handler = handler.clone();
                thread::spawn(move || {
                    let mut stream = stream;
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    seen_srv.lock().unwrap().push(path.to_string());
                    let (status, extra_headers, body) = handler(path);
                    let resp = format!(
                        "HTTP/1.1 {status}\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                });
            }
        });
        (port, seen)
    }

    #[test]
    fn run_pool_sends_only_one_request_when_max_pages_is_one() {
        let (port, seen) = spawn_http_fixture(|path| {
            let body =
                format!("<html><body><main><h1>{path}</h1><p>{TEXT}</p></main></body></html>");
            ("200 OK", "Content-Type: text/html\r\n", body)
        });
        let start = url(&format!("http://127.0.0.1:{port}/docs/"));
        let seeds = ["p1", "p2", "p3", "p4"]
            .into_iter()
            .map(|p| url(&format!("http://127.0.0.1:{port}/docs/{p}")))
            .collect();
        let o = Options {
            start: start.as_str(),
            max_pages: 1,
            exclude: None,
            concurrency: 4,
            pin_host: false,
            allowed_hosts: None,
        };
        let mut state = CrawlState::new(&start, &o, seeds, Vec::new(), None);
        let mut pacer = Pacer {
            level: 4,
            clean_since_ramp: 0,
            draining_wait: None,
            delay: None,
            consecutive_slowdowns: 0,
        };
        let agent = agent_for(true);
        let pool = Pool {
            agent: &agent,
            start: &start,
            exclude: &o.exclude,
            allow_loopback: true,
            pinned: None,
            robots: None,
            workers: 4,
        };
        let dir = tempfile::tempdir().unwrap();
        run_pool(
            pool,
            &|_| true,
            &mut pacer,
            &mut state,
            dir.path(),
            &mut |_, _| {},
        )
        .unwrap();
        let paths = seen.lock().unwrap();
        assert_eq!(
            paths.len(),
            1,
            "expected exactly 1 page request, got {paths:?}"
        );
        assert_eq!(state.pages, 1);
    }

    #[test]
    fn run_pool_saves_good_pages_and_caps_bad_url_at_three_requests() {
        let (port, seen) = spawn_http_fixture(|path| {
            if path == "/docs/bad" {
                (
                    "503 Service Unavailable",
                    "Retry-After: 1\r\n",
                    String::new(),
                )
            } else {
                let body =
                    format!("<html><body><main><h1>{path}</h1><p>{TEXT}</p></main></body></html>");
                ("200 OK", "Content-Type: text/html\r\n", body)
            }
        });
        let start = url(&format!("http://127.0.0.1:{port}/docs/"));
        let seeds = ["bad", "g1", "g2", "g3", "g4", "g5"]
            .into_iter()
            .map(|p| url(&format!("http://127.0.0.1:{port}/docs/{p}")))
            .collect();
        let o = Options {
            start: start.as_str(),
            max_pages: 10,
            exclude: None,
            concurrency: 1,
            pin_host: false,
            allowed_hosts: None,
        };
        let mut state = CrawlState::new(&start, &o, seeds, Vec::new(), None);
        let mut pacer = Pacer {
            level: 1,
            clean_since_ramp: 0,
            draining_wait: None,
            delay: None,
            consecutive_slowdowns: 0,
        };
        let agent = agent_for(true);
        let pool = Pool {
            agent: &agent,
            start: &start,
            exclude: &o.exclude,
            allow_loopback: true,
            pinned: None,
            robots: None,
            workers: 1,
        };
        let dir = tempfile::tempdir().unwrap();
        run_pool(
            pool,
            &|_| true,
            &mut pacer,
            &mut state,
            dir.path(),
            &mut |_, _| {},
        )
        .unwrap();
        let bad_hits = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|p| *p == "/docs/bad")
            .count();
        assert_eq!(state.pages, 5, "all 5 good pages should be saved");
        assert_eq!(bad_hits, 3, "bad URL must get at most 3 requests");
        assert_eq!(state.skipped, 1);
        assert_eq!(state.retries_exhausted, 1);
        let report = state.report(dir.path(), false, (0, 6), 1);
        assert!(report["warning"].is_string(), "expected warning: {report}");
    }

    #[test]
    fn run_pool_fails_when_site_always_returns_503() {
        let (port, _seen) = spawn_http_fixture(|_| {
            (
                "503 Service Unavailable",
                "Retry-After: 1\r\n",
                String::new(),
            )
        });
        let start = url(&format!("http://127.0.0.1:{port}/docs/"));
        let seeds = vec![url(&format!("http://127.0.0.1:{port}/docs/only"))];
        let o = Options {
            start: start.as_str(),
            max_pages: 5,
            exclude: None,
            concurrency: 1,
            pin_host: false,
            allowed_hosts: None,
        };
        let mut state = CrawlState::new(&start, &o, seeds, Vec::new(), None);
        let mut pacer = Pacer {
            level: 1,
            clean_since_ramp: 0,
            draining_wait: None,
            delay: None,
            consecutive_slowdowns: 0,
        };
        let agent = agent_for(true);
        let pool = Pool {
            agent: &agent,
            start: &start,
            exclude: &o.exclude,
            allow_loopback: true,
            pinned: None,
            robots: None,
            workers: 1,
        };
        let dir = tempfile::tempdir().unwrap();
        let err = run_pool(
            pool,
            &|_| true,
            &mut pacer,
            &mut state,
            dir.path(),
            &mut |_, _| {},
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("the site keeps refusing requests"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn report_only_emits_ended_early_warning_when_stopped_by_slowdowns() {
        with_state(5, |state, out| {
            let res = page_result("https://docs.test/a", "https://docs.test/a", TEXT, None);
            commit(state, res, out);
            state.queue.push_back(url("https://docs.test/b"));
            state.slowed = 1;

            let report = state.report(out, false, (0, 2), 1);
            assert!(
                report.get("warning").is_none(),
                "unrelated slowdown must not claim crawl ended early: {report}"
            );

            state.ended_early_by_slowdown = true;
            let report = state.report(out, false, (0, 2), 1);
            let warning = report["warning"].as_str().unwrap_or("");
            assert!(
                warning.contains("crawl ended early after 1 slowed responses"),
                "expected slowdown early-stop warning, got: {warning}"
            );
        });
    }

    #[test]
    fn run_pool_stops_after_consecutive_slowdown_limit_with_many_urls() {
        let (port, seen) = spawn_http_fixture(|_| {
            (
                "503 Service Unavailable",
                "Retry-After: 1\r\n",
                String::new(),
            )
        });
        let start = url(&format!("http://127.0.0.1:{port}/docs/"));
        let seeds = (0..12)
            .map(|i| url(&format!("http://127.0.0.1:{port}/docs/p{i}")))
            .collect();
        let o = Options {
            start: start.as_str(),
            max_pages: 20,
            exclude: None,
            concurrency: 1,
            pin_host: false,
            allowed_hosts: None,
        };
        let mut state = CrawlState::new(&start, &o, seeds, Vec::new(), None);
        let mut pacer = Pacer {
            level: 1,
            clean_since_ramp: 0,
            draining_wait: None,
            delay: None,
            consecutive_slowdowns: 0,
        };
        let agent = agent_for(true);
        let pool = Pool {
            agent: &agent,
            start: &start,
            exclude: &o.exclude,
            allow_loopback: true,
            pinned: None,
            robots: None,
            workers: 1,
        };
        let dir = tempfile::tempdir().unwrap();
        let err = run_pool(
            pool,
            &|_| true,
            &mut pacer,
            &mut state,
            dir.path(),
            &mut |_, _| {},
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("the site keeps refusing requests (HTTP 429/503 or timeouts)"),
            "unexpected error: {err}"
        );
        assert_eq!(state.slowed, MAX_CONSECUTIVE_SLOWDOWNS as usize);
        assert_eq!(
            seen.lock().unwrap().len(),
            MAX_CONSECUTIVE_SLOWDOWNS as usize
        );
    }

    #[test]
    fn loopback_policy_does_not_persist_after_external_redirect() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let external = url("https://example.com/docs/");
        let (allow_loopback, agent) = refresh_loopback_policy(&external, true, agent_for(true));
        assert!(!allow_loopback);
        let err = agent
            .get(&format!("http://127.0.0.1:{port}/"))
            .call()
            .unwrap_err();
        assert!(matches!(err, ureq::Error::HostNotFound), "got {err:?}");
    }

    #[test]
    fn start_host_not_found_is_preserved_as_ssrf_error() {
        let start = url("https://private-dns.example/docs/");
        let err = handle_start_error(&start, ureq::Error::HostNotFound)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("private") || err.contains("unresolvable"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn prepare_rejects_symlink_output_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = tmp.path().join("link");
        crate::test_links::create_dir_link(&real, &link);

        let opts = Options {
            start: "https://example.com/docs/",
            max_pages: 1,
            exclude: None,
            concurrency: 1,
            pin_host: false,
            allowed_hosts: None,
        };
        let out_under_link = link.join("crawl-out");
        let err = prepare(&out_under_link, &opts)
            .err()
            .expect("prepare must reject symlink/junction output dir");
        assert!(
            err.to_string().contains("link") || err.to_string().contains("junction"),
            "unexpected error: {err}"
        );
        #[cfg(windows)]
        let _ = std::fs::remove_dir(&link);
    }
}
