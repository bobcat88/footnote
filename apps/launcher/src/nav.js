// Pure navigation metadata, route resolution, hotkeys, and sidebar pending badge math.
// Kept DOM-free so `node --test` verifies every route, hotkey, and badge rule directly.
import { parseExplicitRoute, parseRoute, resolveInitialRoute } from "./route.js";
import { pendingAutoDocs } from "./autoDocs.js";
import { partitionOwnCorpora } from "./corpora.js";

export const SCREENS = {
  overview: { title: "Overview", note: "this week" },
  search: { title: "Search", note: "Memory, Library and Code" },
  code: { title: "Code" },
  library: { title: "Library", note: "indexed document corpora" },
  inbox: { title: "Review Inbox", note: "pending approvals and index health" },
  memory: { title: "Memory", note: "review and manage saved memories" },
  skills: { title: "Skills", note: "agents' changes, and your review" },
  usage: { title: "Usage", note: "tokens your agents used" },
  activity: { title: "Activity", note: "what Memory did" },
  models: { title: "Models" },
  plugins: { title: "Plugins", note: "optional engine add-ons, verified before use" },
  projects: { title: "Projects" },
  enterprise: { title: "Footnote Enterprise" },
};

/** Legacy or convenience aliases mapped onto canonical screen keys. */
export const ROUTE_ALIASES = {
  review: "inbox",
};

/** Three daily human-agent IHM loop groups in the primary sidebar rail (#150). */
export const NAV_GROUPS = [
  {
    id: "project-map",
    label: "Project & Map",
    items: [
      { id: "overview", label: "Overview" },
      { id: "search", label: "Search", shortcut: "Ctrl K" },
      { id: "code", label: "Code" },
      { id: "library", label: "Library" },
    ],
  },
  {
    id: "review-inbox",
    label: "Review Inbox",
    items: [
      { id: "inbox", label: "Review Inbox" },
      { id: "memory", label: "Memory" },
      { id: "skills", label: "Skills" },
    ],
  },
  {
    id: "telemetry-roi",
    label: "Telemetry & ROI",
    items: [
      { id: "usage", label: "Usage" },
      { id: "activity", label: "Activity" },
    ],
  },
];

/** Infrequent configuration & workspace setup screens grouped at the foot of the rail. */
export const SETUP_ITEMS = [
  { id: "models", label: "Models" },
  { id: "plugins", label: "Plugins" },
  { id: "projects", label: "Projects" },
  { id: "enterprise", label: "Footnote Enterprise", subtitle: "Alias, sign-on, policies" },
];

/** Preserved Ctrl+1..9 keyboard shortcuts for existing screens. */
export const HOTKEY_SCREENS = [
  "overview",
  "search",
  "memory",
  "library",
  "code",
  "projects",
  "models",
  "activity",
  "usage",
];

/** Resolve a `#/...` hash into `[screen]` or `[screen, view]`, applying `ROUTE_ALIASES`. */
export function parseLauncherRoute(hash) {
  return parseRoute(hash, SCREENS, ROUTE_ALIASES);
}

/** Resolve initial route on mount: explicit hash beats saved route, else `overview`. */
export function resolveLauncherRoute(hash, savedRoute) {
  return resolveInitialRoute(hash, savedRoute, SCREENS, ROUTE_ALIASES);
}

/** Parse an explicit hash route without falling back to `overview` (returns `null` when empty/unknown). */
export function parseExplicitLauncherRoute(hash) {
  return parseExplicitRoute(hash, SCREENS, ROUTE_ALIASES);
}

/** Resolve `Ctrl+1..9` / `Ctrl+K` shortcut keys to target screen names, or `null` if unhandled. */
export function hotkeyTarget(key) {
  const lower = String(key ?? "").toLowerCase();
  if (lower === "k") return "search";
  if (lower >= "1" && lower <= "9") return HOTKEY_SCREENS[Number(lower) - 1] ?? null;
  return null;
}

/** Aggregate live pending count for the Review Inbox rail badge across all four review sources. */
export function countInboxPending({
  review = null,
  autoDocs = null,
  options = null,
  corpora = null,
  docs = null,
  projects = null,
  status = null,
} = {}) {
  const optList = options?.options ?? (Array.isArray(options) ? options : []);
  const crawlerOpt = optList.find((o) => o?.key === "library.crawler_enabled");
  const crawlerEnabled = crawlerOpt ? Boolean(crawlerOpt.value) : autoDocs?.crawler_enabled !== false;

  const memories = Array.isArray(review?.pending) ? review.pending.length : 0;
  const skills = Array.isArray(review?.skills_pending) ? review.skills_pending.length : 0;
  const autoPrompts = pendingAutoDocs(autoDocs, crawlerEnabled).length;

  const corporaList = corpora?.corpora ?? status?.products?.library?.corpora ?? [];
  const docsList = docs?.docs ?? (Array.isArray(docs) ? docs : []);
  const { missingCount: missingCorpora } = partitionOwnCorpora(corporaList, docsList);

  const codeCfg = status?.products?.code;
  const codeAvailable = codeCfg?.built !== false && codeCfg?.enabled !== false;
  const missingCodeGraphs = codeAvailable
    ? (projects?.projects ?? []).filter((p) => p?.exists === true && !p.code_graph).length
    : 0;

  return {
    memories,
    skills,
    autoDocs: autoPrompts,
    missingCorpora,
    missingCodeGraphs,
    indexHealth: missingCorpora + missingCodeGraphs,
    total: memories + skills + autoPrompts + missingCorpora + missingCodeGraphs,
  };
}
