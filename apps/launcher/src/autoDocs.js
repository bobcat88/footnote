// Pure helpers for auto-fetching library docs (#633) and passive Library background jobs.

/** Projects waiting for first-time consent when the web crawler is enabled (surfaced both when `auto_docs` is on and off). */
export function pendingAutoDocs(autoData, crawlerEnabled = true) {
  if (!crawlerEnabled || !autoData || autoData.crawler_enabled === false) return [];
  return (autoData.projects ?? []).filter(
    (p) => p.consent === "pending" && (p.libraries?.length ?? 0) > 0,
  );
}

/** Whether a pending project consent prompt can be approved from the UI. */
export function canApprovePending({ autoEnabled, autoLocked, crawlerEnabled } = {}) {
  return Boolean(crawlerEnabled && (autoEnabled || !autoLocked));
}

/** Explanation shown when `library.auto_docs` is off. */
export function autoDocsOffReason(autoEnabled, autoLocked) {
  if (autoEnabled) return "";
  return autoLocked
    ? "Auto-fetch is disabled by your company policy."
    : "Auto-fetch is currently off. Turn it on above or approve a pending project below to fetch its docs.";
}

/** Quarantined page count recorded for one cached doc site entry. */
export function quarantinedCount(doc) {
  const n = Number(doc?.quarantined ?? 0);
  if (Number.isFinite(n) && n > 0) return n;
  return Array.isArray(doc?.quarantined_pages) ? doc.quarantined_pages.length : 0;
}

/** Aggregate quarantined counts and affected library/site names across projects' `last_run` reports. */
export function quarantinedSummary(projects) {
  let count = 0;
  const sites = new Set();
  for (const p of projects ?? []) {
    const run = p?.last_run;
    if (!run) continue;
    const libs = Array.isArray(run.ingested) ? run.ingested : [];
    let projectCount = 0;
    for (const lib of libs) {
      const q = quarantinedCount(lib);
      if (q > 0) {
        projectCount += q;
        sites.add(lib.library || lib.site || p.name || "unknown");
      }
    }
    const reported = Number(run.quarantined ?? 0);
    if (projectCount === 0 && Number.isFinite(reported) && reported > 0) {
      projectCount = reported;
      sites.add(p.name || "unknown");
    }
    count += projectCount;
  }
  return { count, sites: [...sites] };
}

/** Running or queued background Library jobs (`docs.crawl`, `docs.embed`) from `footnote jobs`. */
export function passiveDocJobs(jobs) {
  return (jobs ?? []).filter(
    (j) => (j.kind === "docs.crawl" || j.kind === "docs.embed") && j.state === "running",
  );
}

/** Human-readable consent state for a project's auto-docs setting. */
export function autoDocsConsentLabel(consent) {
  if (consent === "yes") return "Auto-fetch on";
  if (consent === "no") return "Skipped";
  return "Needs answer";
}

/** Format a list of library names or objects (`name`, `version`) with a cap for compact inline display. */
export function formatLibList(libraries, max = 6) {
  const list = (libraries ?? [])
    .map((l) => {
      if (typeof l === "string") return l.trim();
      if (l && typeof l === "object" && l.name) return l.version ? `${l.name}@${l.version}` : String(l.name);
      return "";
    })
    .filter(Boolean);
  const head = list.slice(0, max);
  const rest = list.length - head.length;
  return rest > 0 ? `${head.join(", ")} +${rest} more` : head.join(", ");
}

/** Format the prompt title for a pending project. */
export function promptTitle(project) {
  const n = project?.libraries?.length ?? 0;
  return `Fetch docs for ${n} ${n === 1 ? "library" : "libraries"}?`;
}
