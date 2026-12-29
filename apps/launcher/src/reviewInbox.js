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
import { AGENTS } from "./data.js";
import { countInboxPending } from "./nav.js";
import { formatProvenance, pendingKey, skillsPrereqState } from "./skills.js";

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

/** Engine reads behind the inbox, keyed by the field `buildReviewInbox` takes. */
export const INBOX_READS = [
  ["review", ["memory-review"]],
  ["autoDocs", ["docs", "auto"]],
  ["options", ["options"]],
  ["corpora", ["corpora"]],
  ["docs", ["docs", "list"]],
  ["skillsList", ["skills", "list"]],
];

/**
 * Run each read through `run(...args)` and tolerate failures one by one. `values` holds only the reads that
 * answered, so a caller can merge it over its last good data; `failed` names the rest and `error` is the first
 * failure's message (#569).
 */
export async function readInbox(run, reads = INBOX_READS) {
  const settled = await Promise.allSettled(reads.map(([, args]) => Promise.resolve().then(() => run(...args))));
  const values = {};
  const failed = [];
  let error = null;
  settled.forEach((r, i) => {
    const key = reads[i][0];
    if (r.status === "fulfilled") values[key] = r.value;
    else {
      failed.push(key);
      error ??= String(r.reason?.message ?? r.reason ?? "read failed");
    }
  });
  return { values, failed, error };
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

  // The same object when nothing needs filling in, so an inbox row's `memo` holds across rebuilds.
  const memories = (review?.pending ?? []).map((m) => (Array.isArray(m.tags) ? m : { ...m, tags: [] }));

  const skills = (review?.skills_pending ?? []).map((s) => ({
    ...s,
    key: pendingKey(s),
    provenance: formatProvenance(s),
    changed: Array.isArray(s.changed) ? s.changed : [],
  }));

  const untrustedAgents = (status?.products?.memory?.agents ?? [])
    .filter((a) => Boolean(a?.hooks && a?.hooks_untrusted))
    .map((a) => ({ ...a, name: a.name || AGENTS[a.agent] || a.agent }));
  const droppedHookAgents = (status?.products?.memory?.agents ?? [])
    .filter((a) => Boolean(a?.hooks && a?.hook_coverage?.silent_drop))
    .map((a) => ({ ...a, name: a.name || AGENTS[a.agent] || a.agent }));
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
    droppedHookAgents,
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
