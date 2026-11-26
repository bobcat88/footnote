// Pure helpers for auto-fetching library docs (#633) and passive Library background jobs.

/** Projects waiting for first-time consent when `library.auto_docs` and the web crawler are enabled. */
export function pendingAutoDocs(autoData, crawlerEnabled = true) {
  if (!crawlerEnabled || !autoData || autoData.enabled === false || autoData.crawler_enabled === false) return [];
  return (autoData.projects ?? []).filter(
    (p) => p.consent === "pending" && (p.libraries?.length ?? 0) > 0,
  );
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

/** Format a list of library objects (`name`, `version`) with a cap for compact inline display. */
export function formatLibList(libraries, max = 6) {
  const list = libraries ?? [];
  const head = list.slice(0, max).map((l) => (l.version ? `${l.name}@${l.version}` : l.name));
  const rest = list.length - head.length;
  return rest > 0 ? `${head.join(", ")} +${rest} more` : head.join(", ");
}

/** Format the prompt title for a pending project. */
export function promptTitle(project) {
  const n = project?.libraries?.length ?? 0;
  return `Fetch docs for ${n} ${n === 1 ? "library" : "libraries"}?`;
}
