// Pure aggregation and filtering helpers for the unified Review Inbox screen (#150).
// Tested directly under `node --test`.
import {
  autoDocsOffReason,
  canApprovePending,
  formatLibList,
  pendingAutoDocs,
  promptTitle,
  quarantinedSummary,
} from "./autoDocs.js";
import { corpusName, partitionOwnCorpora } from "./corpora.js";
import { countInboxPending } from "./nav.js";
import { formatProvenance, pendingKey, skillsPrereqState } from "./skills.js";

export const INBOX_TABS = ["all", "memories", "skills", "autoDocs", "index"];

/** Normalize a `#/inbox/<tab>` or `#/review/<tab>` sub-route view to a valid tab id. */
export function resolveInboxTab(view) {
  if (!view) return "all";
  const normalized = String(view).trim().toLowerCase();
  if (normalized === "memories" || normalized === "memory") return "memories";
  if (normalized === "skills" || normalized === "skill") return "skills";
  if (normalized === "autodocs" || normalized === "auto-docs" || normalized === "docs") return "autoDocs";
  if (normalized === "index" || normalized === "corpora" || normalized === "health") return "index";
  return "all";
}

/** One Review Inbox load: its reads through `run` (`footnote`, or `footnoteFresh` for a refresh), a failed one as null.
 * Only while it is the latest load (`isLatest`) does it `write` them and end with `done`, so an older load ending last
 * cannot bring back a replaced list or re-enable decisions while the newer one runs (#298). */
export async function loadInboxOnce({ run, isLatest, write, done }) {
  try {
    const reads = [["memory-review"], ["docs", "auto"], ["options"], ["corpora"], ["docs", "list"], ["skills", "list"]];
    const [review, autoDocs, options, corpora, docs, skillsList] = await Promise.all(
      reads.map((args) => run(...args).catch(() => null)),
    );
    if (isLatest()) write({ review, autoDocs, options, corpora, docs, skillsList });
  } finally {
    if (isLatest()) done();
  }
}

/** Build the unified Review Inbox model from engine reads. */
export function buildReviewInbox({
  review = null,
  autoDocs = null,
  options = null,
  corpora = null,
  docs = null,
  projects = null,
  status = null,
  skillsList = null,
} = {}) {
  const optList = options?.options ?? (Array.isArray(options) ? options : []);
  const findOpt = (k) => optList.find((o) => o?.key === k) ?? null;
  const rewriteOpt = findOpt("memory.skill_rewrite");
  const skillsOpt = findOpt("memory.skills");
  const autoOpt = findOpt("library.auto_docs");
  const crawlerOpt = findOpt("library.crawler_enabled");

  const autoEnabled = Boolean(autoOpt?.value ?? autoDocs?.enabled ?? true);
  const autoLocked = Boolean(autoOpt?.locked);
  const crawlerEnabled = Boolean(crawlerOpt?.value ?? autoDocs?.crawler_enabled ?? true);

  const memories = (review?.pending ?? []).map((m) => ({
    ...m,
    id: m.id,
    tags: Array.isArray(m.tags) ? m.tags : [],
  }));

  const skills = (review?.skills_pending ?? []).map((s) => ({
    ...s,
    key: pendingKey(s),
    provenance: formatProvenance(s),
    changed: Array.isArray(s.changed) ? s.changed : [],
  }));

  const untrustedAgents = (status?.products?.memory?.agents ?? []).filter(
    (a) => Boolean(a?.hooks && a?.hooks_untrusted),
  );
  const skillPrereq = skillsPrereqState({ rewriteOpt, skillsOpt, skillsList });

  const approveAutoAllowed = canApprovePending({ autoEnabled, autoLocked, crawlerEnabled });
  const autoOffReason = autoDocsOffReason(autoEnabled, autoLocked);
  const autoPrompts = pendingAutoDocs(autoDocs, crawlerEnabled).map((p) => ({
    ...p,
    title: promptTitle(p),
    libsLabel: formatLibList(p.libraries, 8),
    hosts: Array.isArray(p.hosts) ? p.hosts : [],
    canApprove: approveAutoAllowed,
  }));
  const quarantined = quarantinedSummary(autoDocs?.projects);

  const corporaList = corpora?.corpora ?? status?.products?.library?.corpora ?? [];
  const docsList = docs?.docs ?? (Array.isArray(docs) ? docs : []);
  const { own } = partitionOwnCorpora(corporaList, docsList);
  const missingCorpora = own
    .filter((c) => c?.exists === false)
    .map((c) => ({ ...c, name: corpusName(c.path) }));
  const unreadableCorpora = own
    .filter((c) => c?.exists == null)
    .map((c) => ({ ...c, name: corpusName(c.path) }));

  const codeCfg = status?.products?.code;
  const codeAvailable = codeCfg?.built !== false && codeCfg?.enabled !== false;
  const missingCodeGraphs = codeAvailable
    ? (projects?.projects ?? [])
        .filter((p) => p?.exists === true && !p.code_graph)
        // The engine reports a project's folder as `path`; the rows and `code-index` read `root`.
        .map((p) => ({ ...p, root: p.root ?? p.path }))
        .filter((p) => typeof p.root === "string" && p.root !== "")
    : [];

  const staleAnchorsLastRun = Number(status?.products?.memory?.clean?.stale_anchors_last_run ?? 0);

  const counts = countInboxPending({
    review,
    autoDocs,
    options,
    corpora,
    docs,
    projects,
    status,
  });

  return {
    counts,
    memories,
    skills,
    rewriteOpt,
    untrustedAgents,
    skillPrereq,
    autoPrompts,
    autoEnabled,
    autoLocked,
    crawlerEnabled,
    autoOffReason,
    quarantined,
    missingCorpora,
    unreadableCorpora,
    missingCodeGraphs,
    codeAvailable,
    staleAnchorsLastRun: Number.isFinite(staleAnchorsLastRun) && staleAnchorsLastRun > 0 ? staleAnchorsLastRun : 0,
  };
}
