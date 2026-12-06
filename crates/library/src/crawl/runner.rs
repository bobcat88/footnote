use super::discovery::{
    SeedDiscovery, SeedLimits, UrlFlags, discover_seeds, robots, write_crawl_manifests,
};
use super::html::extract_page_text;
use super::transport::{
    Fetch, FetchedPage, agent_for, call_validated, fetch, host_matches, is_loopback_host, page,
    pinned_host_for, validate_target,
};
use super::urls::{in_scope, next_url, normalize, page_key, page_url, redirect_scope};
use super::{
    BTreeMap, Context, Duration, HashSet, MAX_CONCURRENCY, Mutex, Options, Path, QuarantinedPage,
    Result, Url, Validators, Value, VecDeque, bail, fs, json, mpsc, thread,
};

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

pub(super) fn is_indexable_content_type(kind: &str) -> bool {
    kind.contains("html") || kind.contains("markdown") || kind.contains("text/plain")
}

pub(super) fn is_likely_usable(outcome: &WorkerOutcome) -> bool {
    matches!(
        outcome,
        WorkerOutcome::Processed(item)
            if item.quarantine.is_none() && item.text.trim().len() >= 50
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
) -> WorkerOutcome {
    match fetch(agent, url, allow_loopback, pinned_ref) {
        Fetch::Page(page) => process_fetched_page(*page, url, start, exclude),
        Fetch::SlowDown(w) => WorkerOutcome::SlowDown(w),
        Fetch::Failed => WorkerOutcome::Failed,
    }
}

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
    match execute_isolated(std::panic::AssertUnwindSafe(|| process_page(page))) {
        Some(processed) => WorkerOutcome::Processed(Box::new(processed)),
        None => WorkerOutcome::Failed,
    }
}

pub fn crawl(out: &Path, o: &Options, progress: &mut dyn FnMut(u64, u64)) -> Result<Value> {
    let start = normalize(Url::parse(o.start).context("start URL")?);
    if !matches!(start.scheme(), "http" | "https") {
        bail!("only http and https URLs can be crawled");
    }
    let allow_loopback = is_loopback_host(&start);
    if !validate_target(&start, allow_loopback) {
        bail!("refusing to crawl private, link-local, or loopback address: {start}");
    }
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
    fs::create_dir_all(out)?;
    let agent = agent_for(allow_loopback);
    let mut landing = None; // the page the start URL redirected to: it may sit outside a folder that has no page of its own
    let mut initial_page = None;
    let start = match call_validated(
        &agent,
        &start,
        allow_loopback,
        pinned.as_deref(),
        None,
        None,
    ) {
        Ok((mut r, last)) => match page(&mut r, &last) {
            Some(mut fetched) => {
                fetched.last = normalize(fetched.last);
                let last = fetched.last.clone();
                landing = Some(last.clone());
                initial_page = Some(fetched);
                redirect_scope(&start, &last)
            }
            None => start,
        },
        Err(ureq::Error::StatusCode(403)) => {
            bail!("refusing cross-host or disallowed redirect from {start}");
        }
        Err(_) => start,
    };
    let pinned_ref = pinned.as_deref();
    let robots = match robots(&agent, &start, allow_loopback, pinned_ref) {
        Ok(rules) => rules,
        Err(why) => bail!(
            "robots.txt of {start} could not be read ({why}); refusing to crawl without it, try again later"
        ),
    };
    let allowed = |u: &Url| robots.as_ref().is_none_or(|r| r.allowed(u.as_str()));
    // robots.txt Crawl-delay means one request at a time with that pause between them.
    let delay = robots
        .as_ref()
        .and_then(|r| r.delay)
        .map(|d| Duration::from_secs_f32(d.clamp(0.0, 60.0)));
    let mut level = if delay.is_some() {
        1
    } else {
        o.concurrency.clamp(1, MAX_CONCURRENCY)
    };

    let SeedDiscovery {
        seeds,
        via_llms,
        via_sitemap,
        mut quarantined,
    } = discover_seeds(
        &agent,
        &start,
        landing,
        allow_loopback,
        pinned_ref,
        SeedLimits {
            delay,
            concurrency: level,
            max_pages: o.max_pages,
        },
    );

    let mut queue: VecDeque<Url> = VecDeque::new();
    let mut linked: VecDeque<Url> = VecDeque::new(); // links found on fetched pages
    let mut turn = 0usize;
    let mut flags = UrlFlags::default();
    let mut written: HashSet<String> = HashSet::new(); // page keys already saved (llms.txt `.md` first, then HTML)
    for u in seeds {
        if in_scope(&u, &start, &o.exclude) && flags.mark_seen(u.as_str()) {
            queue.push_back(u);
        }
    }
    let (mut pages, mut bytes, mut skipped, mut empty_pages, mut slowed) =
        (0usize, 0u64, 0usize, 0usize, 0usize);
    let mut urls = serde_json::Map::new();
    let mut meta = serde_json::Map::new(); // file -> fetched URL, provenance, and validators, for `docs refresh`
    if o.max_pages > 0 {
        let worker_count = if delay.is_some() {
            1
        } else {
            MAX_CONCURRENCY.min(o.max_pages.max(1))
        };
        let (task_tx, task_rx) = mpsc::channel::<CrawlTask>();
        let task_rx = Mutex::new(task_rx);
        let loop_res: Result<()> = thread::scope(|scope| {
            // Owned inside the scope closure so every exit path drops it before workers are joined.
            let task_tx = task_tx;
            let (res_tx, res_rx) = mpsc::channel::<WorkerResult>();
            for _ in 0..worker_count {
                let task_rx = &task_rx;
                let res_tx = res_tx.clone();
                let agent = &agent;
                let start = &start;
                let exclude = &o.exclude;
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
                                process_fetched_page(page, &task.url, start, exclude)
                            } else {
                                fetch_and_process(
                                    agent,
                                    &task.url,
                                    start,
                                    exclude,
                                    allow_loopback,
                                    pinned_ref,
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
            drop(res_tx);

            const MAX_REORDER_BUFFER: usize = MAX_CONCURRENCY * 8;
            let mut in_flight = 0usize;
            let mut next_seq = 0u64;
            let mut next_commit_seq = 0u64;
            let mut ready: BTreeMap<u64, WorkerResult> = BTreeMap::new();
            let mut ready_usable = 0usize;
            let mut draining_wait: Option<Duration> = None;
            if let Some(delay) = delay {
                thread::sleep(delay);
            }
            let mut clean_since_ramp = 0usize;

            loop {
                if pages >= o.max_pages {
                    break;
                }
                while draining_wait.is_none()
                    && in_flight < level
                    && pages + ready_usable < o.max_pages
                    && ready.len() < MAX_REORDER_BUFFER
                {
                    let Some(u) = next_url(&mut queue, &mut linked, &mut turn) else {
                        break;
                    };
                    if !flags.mark_taken(u.as_str()) {
                        continue;
                    }
                    if !allowed(&u) {
                        skipped += 1;
                        continue;
                    }
                    let prefetched = initial_page
                        .as_ref()
                        .is_some_and(|page| page.last == u)
                        .then(|| initial_page.take())
                        .flatten();
                    let seq = next_seq;
                    next_seq += 1;
                    if task_tx
                        .send(CrawlTask {
                            seq,
                            url: u,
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
                    draining_wait = Some(draining_wait.map_or(w, |cur| cur.max(w)));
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
                    let mut note_clean = || {
                        if draining_wait.is_none() && delay.is_none() {
                            clean_since_ramp += 1;
                            if clean_since_ramp >= level {
                                level = (level + 1).min(MAX_CONCURRENCY);
                                clean_since_ramp = 0;
                            }
                        }
                    };
                    match res.outcome {
                        WorkerOutcome::SlowDown(_) => {
                            slowed += 1;
                            flags.clear_taken(res.url.as_str());
                            queue.push_front(res.url); // asked again later, at a lower level
                        }
                        WorkerOutcome::Failed => {
                            skipped += 1;
                            note_clean();
                        }
                        WorkerOutcome::Ignored => {
                            note_clean();
                        }
                        WorkerOutcome::Processed(item) => {
                            note_clean();
                            if item.last != res.url && !flags.mark_seen(item.last.as_str()) {
                                continue; // a redirect to a page already taken
                            }
                            if let Some(reason) = item.quarantine {
                                quarantined.push(QuarantinedPage {
                                    url: item.last.as_str().to_string(),
                                    sha256: item.validators.hash.clone(),
                                    fetched_at: item.validators.fetched_at,
                                    reason: reason.to_string(),
                                });
                                skipped += 1;
                                continue;
                            }
                            for l in item.discovered_links {
                                // a link to a page the sitemap lists is queued again, so it is fetched early
                                if in_scope(&l, &start, &o.exclude)
                                    && !flags.is_taken(l.as_str())
                                    && flags.mark_linked_and_seen(l.as_str())
                                {
                                    linked.push_back(l);
                                }
                            }
                            if item.text.trim().len() < 50 {
                                skipped += 1; // empty main content: probably rendered by JavaScript
                                empty_pages += 1;
                                continue;
                            }
                            if !written.insert(page_key(&item.last)) {
                                continue; // the same page in another form (Markdown and HTML both listed)
                            }
                            pages += 1;
                            bytes += item.text.len() as u64;
                            let file = format!("{pages}.md");
                            fs::write(out.join(&file), &item.text)?;
                            meta.insert(
                                file.clone(),
                                json!({
                                    "url": item.last.as_str(),
                                    "sha256": item.validators.hash,
                                    "fetched_at": item.validators.fetched_at,
                                    "validators": item.validators,
                                }),
                            );
                            urls.insert(file, json!(page_url(&item.last)));
                            progress(pages as u64, bytes);
                            if pages >= o.max_pages {
                                break;
                            }
                        }
                    }
                }

                if slowed > 50 && pages == 0 {
                    bail!("the site keeps refusing requests (HTTP 429/503 or timeouts)");
                }
                if slowed > 500 || pages >= o.max_pages {
                    break;
                }
                if in_flight == 0 {
                    if let Some(w) = draining_wait.take() {
                        level = (level / 2).max(1);
                        clean_since_ramp = 0;
                        thread::sleep(delay.map_or(w, |d| w.max(d)));
                    } else if let Some(d) = delay
                        && !(queue.is_empty() && linked.is_empty())
                    {
                        thread::sleep(d);
                    }
                }
            }

            drop(task_tx);
            drop(res_rx);
            Ok(())
        });
        loop_res?;
    }
    write_crawl_manifests(out, &start, o.max_pages, &urls, &meta, &quarantined)?;
    let mut out_val = json!({"pages": pages, "bytes": bytes, "skipped": skipped, "empty_pages": empty_pages,
        "quarantined": quarantined.len(), "quarantined_pages": quarantined, "queued_left": queue.len() + linked.len(),
        "discovered": {"llms_txt": via_llms, "sitemap": via_sitemap}, "out": out, "robots_txt": robots.is_some(),
        "concurrency": level, "slowed_down": slowed});
    if pages == 0 && empty_pages > 0 {
        let unit = if empty_pages == 1 { "page" } else { "pages" };
        out_val["warning"] = json!(format!(
            "{empty_pages} {unit}, no text: the site may need JavaScript"
        ));
    }
    Ok(out_val)
}
