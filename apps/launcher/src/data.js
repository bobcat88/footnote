// Reads from the engine. In the app, through the Tauri `footnote` command (read-only allowlist in src-tauri/src/main.rs).
// In a plain browser, only with `?mock=1&state=ok|empty|missing|loading`: invented sample data for the QLoop screenshots,
// left out of the app's build (`__MOCK__`, vite.config.js).
import { getCurrentWindow } from "@tauri-apps/api/window";
import { compactNum, num, shortDate } from "./format.js";
export { compactNum, num, shortDate };

export const inApp = typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;

const MOCK = typeof __MOCK__ === "undefined" || __MOCK__; // `node --test` runs this file without Vite

let tauriInvokePromise = null;
function invokeTauri(command, payload) {
  tauriInvokePromise ??= import("@tauri-apps/api/core").then((m) => m.invoke);
  return tauriInvokePromise.then((fn) => fn(command, payload));
}

let fixturesPromise = null;
function loadFixtures() {
  fixturesPromise ??= import("./fixtures.js");
  return fixturesPromise;
}

const mockParams = () =>
  typeof location !== "undefined"
    ? new URLSearchParams(location.search || location.hash.split("?")[1] || "")
    : new URLSearchParams();
const getMockState = () => {
  const p = mockParams();
  return p.get("mock") ? p.get("state") || "ok" : null;
};
const getMockDelay = () => {
  const raw = Number(mockParams().get("delay"));
  return Number.isFinite(raw) && raw > 0 ? Math.min(raw, 15_000) : 0;
};

const mockUpdateCheck = { value: true };
const mockLeanState = { rules: null, prose: null };
let mockPrunedMissing = false;
// The memory health card (#312): what "Run now" recorded and the lifetimes typed since, per page load.
const mockHealthState = { last: undefined, handoff: null, session: null };
const mockSkillState = { rewrite: null, skills: null, synced: false };
const mockLibraryState = { crawler: null, autoDocs: null, added: [], installed: [], reindexed: new Set() };
const mockPluginState = new Map(); // plugin id -> "installed" | "removed", after a mock install, upgrade or remove
const mockPluginRow = (p, how) => (how === "installed"
  ? { ...p, installed: true, enabled: true, verified: true, needs_upgrade: false, abi_mismatch: false, installed_version: p.version,
    abi_version: p.required_abi_version, size_bytes: p.estimated_bytes, last_verified: Math.floor(Date.now() / 1000),
    path: p.path ?? `C:/Users/sample/AppData/Local/footnote/plugins/${p.id}/${p.id}.dll` }
  : { ...p, installed: false, enabled: false, verified: false, needs_upgrade: false, abi_mismatch: false, installed_version: null,
    abi_version: null, size_bytes: null, last_verified: null, path: null });
const mockInboxState = {
  reviewedMemoryIds: new Set(),
  reviewedSkillKeys: new Set(),
  autoDocsAnswers: new Map(),
  removedCorpora: new Set(),
  indexedProjects: new Set(),
};

export const DEFAULT_FRESH_MS = 1_500;
export const DEFAULT_STALE_MS = 30_000;
export const DEFAULT_MAX_CACHE_ENTRIES = 128;

/** Classify a `footnote` CLI invocation for SWR read caching vs domain invalidation. */
export function classifyCommand(rawArgs) {
  const args = rawArgs.map(String);
  const cmd = args[0] ?? "";
  const sub = args[1] ?? "";
  if (cmd === "status") return { kind: "read", domain: "status" };
  if (cmd === "projects") {
    return args.length === 1 || sub.startsWith("-")
      ? { kind: "read", domain: "projects" }
      : { kind: "mutation", domains: ["projects", "status", "code-map"] };
  }
  if (cmd === "activity") return { kind: "read", domain: "activity" };
  if (cmd === "options") return { kind: "read", domain: "options" };
  if (cmd === "models") {
    return sub === "list"
      ? { kind: "read", domain: "models" }
      : { kind: "mutation", domains: ["models", "status", "options", "plugins"] };
  }
  if (cmd === "corpora") {
    return args.length === 1 || sub.startsWith("-")
      ? { kind: "read", domain: "corpora" }
      : { kind: "mutation", domains: ["corpora", "status", "docs"] };
  }
  if (cmd === "docs") {
    const isReadAuto = sub === "auto" && !args.slice(2).some((a) => a === "--yes" || a === "--no");
    return sub === "list" || isReadAuto
      ? { kind: "read", domain: "docs" }
      : { kind: "mutation", domains: ["docs", "corpora", "status"] };
  }
  if (cmd === "skills") {
    if (sub === "list") return { kind: "read", domain: "skills" };
    if (sub === "diff") return { kind: "uncached" };
    return { kind: "mutation", domains: ["skills", "memory", "status"] };
  }
  if (cmd === "usage") {
    return args.includes("--sync-prices")
      ? { kind: "mutation", domains: ["usage"] }
      : { kind: "read", domain: "usage" };
  }
  if (cmd === "code-map") return { kind: "read", domain: "code-map" };
  if (cmd === "readiness") return { kind: "uncached" };
  if (cmd === "memory-clean") {
    return args.includes("--stale-anchors")
      ? { kind: "uncached" }
      : { kind: "mutation", domains: ["memory", "status", "activity", "projects"] };
  }
  if (cmd === "memory" && sub === "health") {
    return args.length === 3 && args[2] === "--last"
      ? { kind: "read", domain: "memory-health" }
      : { kind: "mutation", domains: ["memory-health", "memory", "status", "activity", "projects"] };
  }
  if (cmd === "memory-list" || cmd === "memory-review") return { kind: "read", domain: "memory" };
  if (cmd === "config" && sub === "get") return { kind: "read", domain: "options" };
  if (cmd === "config" && sub === "set") return { kind: "mutation", domains: ["options", "status", "docs", "corpora"] };
  if (cmd === "forget" || cmd === "memory-restore" || cmd === "remember") {
    return { kind: "mutation", domains: ["memory", "status", "activity", "projects"] };
  }
  if (cmd === "gpu") return { kind: "mutation", domains: ["status", "options", "plugins"] };
  if (cmd === "plugins") {
    if (sub === "list") return { kind: "read", domain: "plugins" };
    // Even without `--yes`, company `pre_approve` installs/upgrades at once, so invalidate caches.
    const domains = ["plugins", "status", "options"];
    // Switching the GGUF runtime changes whether GGUF models can run.
    return { kind: "mutation", domains: sub === "select" || sub === "reset" ? [...domains, "models"] : domains };
  }
  if (cmd === "code-index") {
    return args.includes("--preview")
      ? { kind: "uncached" }
      : { kind: "mutation", domains: ["projects", "status", "code-map"] };
  }
  if (cmd === "code-index-offer") {
    return sub === "status"
      ? { kind: "uncached" }
      : { kind: "mutation", domains: ["projects", "status"] };
  }
  if (cmd === "agent-ask" || cmd === "agent-commit") return { kind: "mutation", domains: ["projects", "activity"] };
  if (cmd === "install" || cmd === "uninstall") return { kind: "mutation", domains: ["status", "options"] };
  return { kind: "uncached" };
}

/** Pure configurable SWR cache + in-flight dedup + domain invalidation wrapper around `exec(args)`. */
export function createFootnoteClient({
  exec,
  now = () => Date.now(),
  freshMs = DEFAULT_FRESH_MS,
  staleMs = DEFAULT_STALE_MS,
  maxEntries = DEFAULT_MAX_CACHE_ENTRIES,
  keyPrefix = () => "",
  shouldBypass = () => false,
  maxConcurrent = 0,
} = {}) {
  const cache = new Map(); // key -> { value, fetchedAt, domain }
  const inFlight = new Map(); // key -> { promise, domain, gen }
  const domainGen = new Map(); // domain -> number
  const stats = { hits: 0, swrHits: 0, dedupHits: 0, misses: 0, invalidations: 0 };

  const genOf = (domain) => domainGen.get(domain) ?? 0;
  const cacheKey = (args) => `${keyPrefix()}\0${args.join("\0")}`;

  // Cached reads each spawn an engine process: let at most `maxConcurrent` run at once (0 = no limit).
  let active = 0;
  const queue = [];
  const execLimited = (args) => {
    const direct = () => new Promise((resolve) => resolve(exec(args)));
    if (maxConcurrent <= 0) return direct();
    const release = () => {
      active--;
      queue.shift()?.();
    };
    const go = () => {
      active++;
      const p = direct();
      p.then(release, release);
      return p;
    };
    if (active < maxConcurrent) return go();
    return new Promise((resolve, reject) => queue.push(() => go().then(resolve, reject)));
  };

  const invalidate = (domains) => {
    const list = Array.isArray(domains) ? domains : [domains];
    const target = new Set(list.filter(Boolean));
    if (target.size === 0) return;
    stats.invalidations++;
    for (const d of target) domainGen.set(d, genOf(d) + 1);
    for (const [k, entry] of cache) {
      if (target.has(entry.domain)) cache.delete(k);
    }
    for (const [k, req] of inFlight) {
      if (target.has(req.domain)) inFlight.delete(k);
    }
  };

  const clear = () => {
    cache.clear();
    inFlight.clear();
    domainGen.clear();
  };

  const setCache = (key, entry) => {
    for (const [k, existing] of cache) {
      if (entry.fetchedAt - existing.fetchedAt >= staleMs) cache.delete(k);
    }
    cache.delete(key);
    if (maxEntries <= 0) return;
    cache.set(key, entry);
    while (cache.size > maxEntries) {
      const oldestKey = cache.keys().next().value;
      cache.delete(oldestKey);
    }
  };

  const startFetch = (key, domain, args) => {
    const existing = inFlight.get(key);
    const currentGen = genOf(domain);
    if (existing && existing.gen === currentGen) {
      return existing.promise;
    }
    const promise = execLimited(args)
      .then((value) => {
        if (genOf(domain) === currentGen) {
          setCache(key, { value, fetchedAt: now(), domain });
        }
        return value;
      })
      .finally(() => {
        const cur = inFlight.get(key);
        if (cur && cur.promise === promise) inFlight.delete(key);
      });
    inFlight.set(key, { promise, domain, gen: currentGen });
    return promise;
  };

  // `maxStaleMs` narrows how old an answer may be served while it revalidates: a slow poll passes its `maxAgeMs`.
  const run = (args, { force = false, maxAgeMs = freshMs, maxStaleMs = staleMs } = {}) => {
    const spec = classifyCommand(args);
    if (shouldBypass(args) || spec.kind === "uncached") {
      return new Promise((resolve) => resolve(exec(args)));
    }
    if (spec.kind === "mutation") {
      return new Promise((resolve) => resolve(exec(args))).then((res) => {
        invalidate(spec.domains);
        return res;
      });
    }
    const key = cacheKey(args);
    if (!force && cache.has(key)) {
      const entry = cache.get(key);
      const age = now() - entry.fetchedAt;
      if (age < maxAgeMs) {
        stats.hits++;
        cache.delete(key);
        cache.set(key, entry);
        return Promise.resolve(entry.value);
      }
      if (age < maxStaleMs) {
        stats.swrHits++;
        cache.delete(key);
        cache.set(key, entry);
        // Revalidate in background while returning stale data immediately; ignore background failures.
        startFetch(key, spec.domain, args).catch(() => {});
        return Promise.resolve(entry.value);
      }
      cache.delete(key);
    } else if (force) {
      cache.delete(key);
      const existing = inFlight.get(key);
      if (existing) inFlight.delete(key);
      domainGen.set(spec.domain, genOf(spec.domain) + 1);
    }
    const existing = inFlight.get(key);
    if (existing && existing.gen === genOf(spec.domain)) {
      stats.dedupHits++;
      return existing.promise;
    }
    stats.misses++;
    return startFetch(key, spec.domain, args);
  };

  return { run, invalidate, clear, stats, cache, inFlight };
}

async function execEngine(args) {
  if (inApp) return invokeTauri("footnote", { args });
  if (!MOCK) return Promise.reject("ENGINE_MISSING");
  const mockState = getMockState();
  if (mockState === "loading") return new Promise(() => {});
  if (mockState === "missing") return Promise.reject("ENGINE_MISSING");
  if (mockState === "installing" && args[0] === "models" && args[1] === "install") return new Promise(() => {});
  if (mockState === "gpu_downloading" && args[0] === "gpu" && args[1] === "enable") return new Promise(() => {});
  // A consented plugin download never answers in this state, so its progress and Cancel stay on screen.
  if (mockState === "plugin_downloading" && args[0] === "plugins" && args.includes("--yes") && !args.includes("--from")) {
    return new Promise(() => {});
  }
  if (mockState) {
    const { fixtures } = await loadFixtures();
    const key = args.join(" ");
    if (args[0] === "config" && args[2] === "launcher.update_check" && mockState !== "off") {
      if (args[1] === "set") mockUpdateCheck.value = args[3] === "true";
      return Promise.resolve({ key: args[2], default: true, value: mockUpdateCheck.value, locked: false, reason: null, source: "default" });
    }
    const set = fixtures[mockState] ?? fixtures.ok;
    if (args[0] === "corpora" && args[1] === "index" && args[2] && mockState !== "off") {
      const folder = String(args[2]);
      if (folder.toLowerCase().includes("empty")) {
        return Promise.reject(`no supported documents found in ${folder}`);
      }
      const slug = folder.replace(/\\/g, "/").split("/").filter(Boolean).pop()?.toLowerCase() || "local-corpus";
      const db = `C:/Users/sample/AppData/Local/footnote/corpora/${slug}.db`;
      if (!mockLibraryState.added.some((c) => c.path === db)) mockLibraryState.added.push({ path: db, exists: true, index: "built" });
      return Promise.resolve({ db, name: slug, folder, indexed: 12, unchanged: 0, chunks: 48, lexical_index: "ready", embedding: "skipped" });
    }
    if (args[0] === "corpora" && args[1] === "add" && args[2] && mockState !== "off") {
      const file = String(args[2]);
      if (file.toLowerCase().includes("third-party")) {
        return Promise.reject(`${file} is not a Footnote corpus database (only Footnote-indexed .db files are supported; use \`footnote corpora index <folder>\` to index local documents)`);
      }
      if (!mockLibraryState.added.some((c) => c.path === file)) mockLibraryState.added.push({ path: file, exists: true });
      return Promise.resolve({ corpora: [...(set.corpora?.corpora ?? []), ...mockLibraryState.added] });
    }
    if (args[0] === "docs" && args[1] === "install" && args[2] && mockState !== "off") {
      const file = String(args[2]);
      const base = file.replace(/\\/g, "/").split("/").pop()?.replace(/\.fnbundle$/i, "") || "local-bundle";
      const entry = { site: base, version: "local", ecosystem: null, used_by: [], pages: 142, bytes: 4_800_000, modified_unix: 1764115200,
        db: `C:/Users/sample/AppData/Local/footnote/docs/${base}/local.db`, state: "ready" };
      if (!mockLibraryState.installed.some((d) => d.db === entry.db)) mockLibraryState.installed.push(entry);
      return Promise.resolve({ installed: base, version: "local", pages: 142, licence: "Apache-2.0", db: entry.db });
    }
    // Build a corpus's keyword index (#425): a short wait, then the row reads `built`.
    if (args[1] === "reindex" && args[2] && mockState !== "off" && (args[0] === "docs" || args[0] === "corpora")) {
      const key = args[0] === "docs" ? `${args[2]}@${args[4]}` : String(args[2]);
      const delay = getMockDelay() || 1200;
      return new Promise((resolve) => setTimeout(() => {
        mockLibraryState.reindexed.add(key);
        resolve(args[0] === "docs"
          ? { built: [{ site: args[2], version: args[4], index: "built", was: "missing", ms: delay }] }
          : { db: key, index: "built", was: "missing", ms: delay });
      }, delay));
    }
    // The most specific sample wins (`code-map --root x --block src` before `code-map`).
    const hit = Object.entries(set).filter(([k]) => key === k || key.startsWith(k + " ")).sort((a, b) => b[0].length - a[0].length)[0];
    if (!hit) return Promise.reject(`no sample for: footnote ${key}`);
    const val = structuredClone(hit[1]);
    if (args[0] === "plugins" && typeof val?.error !== "string" && mockState !== "off") {
      if (args[1] === "install" && val?.installed === true) mockPluginState.set(args[2], "installed");
      if (args[1] === "remove" && val?.removed === true) mockPluginState.set(args[2], "removed");
      if (args[1] === "upgrade") for (const u of val?.upgraded ?? []) mockPluginState.set(u.id, "installed");
      if (args[1] === "list" && Array.isArray(val?.plugins)) {
        val.plugins = val.plugins.map((p) => (mockPluginState.has(p.id) ? mockPluginRow(p, mockPluginState.get(p.id)) : p));
      }
    }
    // As the engine: only rows known to be gone (`exists: false`) are removed; rows it could not check (`null`) stay.
    if (args[0] === "corpora" && args[1] === "prune" && args[2] === "--missing") {
      mockPrunedMissing = true;
      const rows = (set.corpora?.corpora ?? []).filter((c) => !mockInboxState.removedCorpora.has(c.path));
      const missing = rows.filter((c) => c.exists === false).map((c) => c.path);
      const unchecked = rows.filter((c) => c.exists == null).length;
      return Promise.resolve({ removed: missing, count: missing.length, unchecked });
    }
    if (args[0] === "corpora" && args[1] === "remove" && args[2]) {
      mockInboxState.removedCorpora.add(args[2]);
    }
    if (args[0] === "corpora" && args.length === 1 && Array.isArray(val?.corpora)) {
      const base = (mockPrunedMissing ? val.corpora.filter((c) => c.exists !== false) : val.corpora).filter(
        (c) => !mockInboxState.removedCorpora.has(c.path),
      );
      val.corpora = [...base, ...mockLibraryState.added.filter((a) => !base.some((b) => b.path === a.path))]
        .map((c) => (mockLibraryState.reindexed.has(c.path) ? { ...c, index: "built" } : c));
    }
    if (args[0] === "docs" && args[1] === "auto" && (args[2] === "--yes" || args[2] === "--no") && args[3]) {
      mockInboxState.autoDocsAnswers.set(args[3], args[2] === "--yes" ? "yes" : "no");
    }
    if (args[0] === "docs" && args[1] === "auto" && args.length === 2 && val && typeof val === "object") {
      if (mockLibraryState.autoDocs != null) val.enabled = mockLibraryState.autoDocs;
      if (mockLibraryState.crawler != null) val.crawler_enabled = mockLibraryState.crawler;
      if (Array.isArray(val.projects)) {
        val.projects = val.projects.map((p) => {
          const ans = mockInboxState.autoDocsAnswers.get(p.root);
          return ans ? { ...p, consent: ans } : p;
        });
      }
    }
    if ((args[0] === "memory-restore" || args[0] === "forget") && args[1] != null && typeof val?.error !== "string") {
      mockInboxState.reviewedMemoryIds.add(String(args[1]));
    }
    if (args[0] === "skills" && (args[1] === "approve" || args[1] === "reject") && args[2] && typeof val?.error !== "string") {
      const idx = args.indexOf("--project");
      const scope = idx >= 0 && args[idx + 1] ? args[idx + 1] : "global";
      mockInboxState.reviewedSkillKeys.add(`${scope}/${args[2]}`);
    }
    if (args[0] === "memory-review" && val && typeof val === "object") {
      if (Array.isArray(val.pending)) {
        val.pending = val.pending.filter((m) => !mockInboxState.reviewedMemoryIds.has(String(m.id)));
      }
      if (Array.isArray(val.skills_pending)) {
        val.skills_pending = val.skills_pending.filter(
          (s) => !mockInboxState.reviewedSkillKeys.has(`${s.scope || "global"}/${s.name}`),
        );
      }
    }
    if (args[0] === "code-index" && args[1] && typeof val?.error !== "string") {
      mockInboxState.indexedProjects.add(args[1]);
    }
    if (args[0] === "projects" && Array.isArray(val?.projects)) {
      val.projects = val.projects.map((p) =>
        mockInboxState.indexedProjects.has(p.root) ? { ...p, code_graph: true } : p,
      );
    }
    if (args[0] === "docs" && args[1] === "list" && Array.isArray(val?.docs)) {
      val.docs = [...val.docs, ...mockLibraryState.installed.filter((d) => !val.docs.some((b) => b.db === d.db))]
        .map((d) => (mockLibraryState.reindexed.has(`${d.site}@${d.version}`) ? { ...d, index: "built" } : d));
    }
    if (args[0] === "memory" && args[1] === "health" && typeof val === "object" && val && typeof val.error !== "string") {
      if (args.length === 2) {
        mockHealthState.last = { ran_at: Math.floor(Date.now() / 1000), trigger: "cli", handoffs: val.handoffs, sessions: val.sessions, error: null };
      } else if (mockHealthState.last !== undefined) {
        val.last = mockHealthState.last;
      }
    }
    if (args[0] === "config" && args[1] === "set" && typeof val?.error !== "string" && mockState !== "off") {
      if (args[2] === "memory.handoff_ttl_hours") mockHealthState.handoff = Number(args[3]);
      if (args[2] === "memory.session_ttl_days") mockHealthState.session = Number(args[3]);
      if (args[2] === "memory.lean_rules") mockLeanState.rules = args[3] === "true";
      if (args[2] === "memory.lean_prose") mockLeanState.prose = args[3];
      if (args[2] === "memory.skill_rewrite") mockSkillState.rewrite = args[3] === "true";
      if (args[2] === "memory.skills") mockSkillState.skills = args[3] === "true";
      if (args[2] === "library.auto_docs") mockLibraryState.autoDocs = args[3] === "true";
      if (args[2] === "library.crawler_enabled") mockLibraryState.crawler = args[3] === "true";
    }
    if (args[0] === "skills" && args[1] === "sync" && typeof val?.error !== "string" && mockState !== "off") {
      mockSkillState.synced = true;
    }
    if (args[0] === "skills" && args[1] === "list" && mockSkillState.synced && Array.isArray(val?.detected) && (!Array.isArray(val?.themes) || val.themes.length === 0)) {
      val.themes = val.detected.map((d) => ({ theme: d.theme, skills: d.skills }));
      val.detected = val.detected.map((d) => ({ ...d, indexed: true }));
    }
    if (args[0] === "options" && Array.isArray(val?.options)) {
      for (const o of val.options) {
        if (!o.locked && o.key === "memory.lean_rules" && mockLeanState.rules != null) o.value = mockLeanState.rules;
        if (!o.locked && o.key === "memory.lean_prose" && mockLeanState.prose != null) o.value = mockLeanState.prose;
        if (!o.locked && o.key === "memory.skill_rewrite" && mockSkillState.rewrite != null) o.value = mockSkillState.rewrite;
        if (!o.locked && o.key === "memory.skills" && mockSkillState.skills != null) o.value = mockSkillState.skills;
        if (!o.locked && o.key === "memory.handoff_ttl_hours" && mockHealthState.handoff != null) o.value = mockHealthState.handoff;
        if (!o.locked && o.key === "memory.session_ttl_days" && mockHealthState.session != null) o.value = mockHealthState.session;
        if (!o.locked && o.key === "library.crawler_enabled" && mockLibraryState.crawler != null) o.value = mockLibraryState.crawler;
      }
    }
    const delay = typeof val?._delayMs === "number" ? val._delayMs : getMockDelay();
    if (val && typeof val === "object" && "_delayMs" in val) delete val._delayMs;
    const finish = () => (typeof val?.error === "string" ? Promise.reject(val.error) : Promise.resolve(val));
    return delay > 0 ? new Promise((resolve, reject) => setTimeout(() => finish().then(resolve, reject), delay)) : finish();
  }
  return Promise.reject("ENGINE_MISSING");
}

/** Startup and focus bursts queue behind this many engine processes at a time. */
export const MAX_CONCURRENT_READS = 3;
/** Summary reads (the inbox counts) reuse a cached answer this long before revalidating. */
export const SUMMARY_FRESH_MS = 10_000;

const defaultClient = createFootnoteClient({
  exec: execEngine,
  keyPrefix: () => (inApp ? "app" : getMockState() || "none"),
  shouldBypass: () => !inApp && (getMockState() === "loading" || getMockState() === "missing"),
  maxConcurrent: MAX_CONCURRENT_READS,
});

export function footnote(...args) {
  return defaultClient.run(args);
}

/** Like `footnote`, but a cached answer younger than `maxAgeMs` is used without revalidating. */
export function footnoteRecent(maxAgeMs, ...args) {
  return defaultClient.run(args, { maxAgeMs });
}

/** Like `footnoteRecent`, but an older answer is never served: the caller waits for the new one. For slow polls. */
export function footnoteCurrent(maxAgeMs, ...args) {
  return defaultClient.run(args, { maxAgeMs, maxStaleMs: maxAgeMs });
}

export function footnoteFresh(...args) {
  return defaultClient.run(args, { force: true });
}

export function invalidateCache(domains) {
  defaultClient.invalidate(domains);
}

export const DIFF_IMPACT_DEPTH_MIN = 1;
export const DIFF_IMPACT_DEPTH_MAX = 5;
export const DEFAULT_DIFF_IMPACT_DEPTH = 3;

/** Clamp diff-impact traversal depth to the allowlisted `1..=5` range. */
export function clampDiffImpactDepth(depth) {
  const n = Number(depth);
  if (!Number.isFinite(n)) return DEFAULT_DIFF_IMPACT_DEPTH;
  return Math.min(DIFF_IMPACT_DEPTH_MAX, Math.max(DIFF_IMPACT_DEPTH_MIN, Math.trunc(n)));
}

/** Run `code-impact --diff` on demand for working-tree changes against HEAD. */
export function readDiffImpact(root, { depth = DEFAULT_DIFF_IMPACT_DEPTH, exec = footnote } = {}) {
  return exec("code-impact", "--diff", "--depth", String(clampDiffImpactDepth(depth)), "--root", root);
}

/** Run `code-dead` on demand for unreachable-label and unreferenced-program candidates. */
export function readDeadCode(root, { exec = footnote } = {}) {
  return exec("code-dead", "--root", root);
}

/** Run an async poller on `ms` cadence while visible, pausing on `document.hidden` with an in-flight guard. */
export async function windowIsVisible() {
  if (!inApp) return true;
  return getCurrentWindow().isVisible();
}

export function pollVisible(
  fn,
  ms,
  { immediate = false, tickOnResume = true, nativeVisible = false, isWindowVisible = windowIsVisible, doc = typeof document !== "undefined" ? document : null, now = () => Date.now() } = {},
) {
  let stopped = false;
  let inFlight = false;
  let timer = null;
  let lastTick = -Infinity;
  const isHidden = () => Boolean(doc?.hidden);
  const clear = () => {
    if (timer !== null) {
      clearInterval(timer);
      timer = null;
    }
  };
  const tick = async () => {
    if (stopped || inFlight || isHidden()) return;
    inFlight = true;
    if (nativeVisible) {
      try {
        if (!(await isWindowVisible()) || stopped || isHidden()) { inFlight = false; return; }
      } catch { inFlight = false; return; }
    }
    lastTick = now();
    let res;
    try {
      res = fn();
    } catch {
      inFlight = false;
      return;
    }
    if (res && typeof res.then === "function") {
      Promise.resolve(res).then(
        () => { inFlight = false; },
        () => { inFlight = false; },
      );
    } else {
      inFlight = false;
    }
  };
  const start = () => {
    if (stopped || timer !== null || isHidden()) return;
    timer = setInterval(tick, ms);
  };
  const onVis = () => {
    if (stopped) return;
    if (isHidden()) {
      clear();
    } else {
      // A quick tab switch does not re-poll: the last answer is under one period old.
      if (tickOnResume && now() - lastTick >= ms) tick();
      start();
    }
  };
  if (!isHidden()) {
    if (immediate) tick();
    start();
  }
  doc?.addEventListener?.("visibilitychange", onVis);
  const onFocus = () => { if (nativeVisible && now() - lastTick >= ms) tick(); };
  if (nativeVisible) globalThis.addEventListener?.("focus", onFocus);
  return () => {
    stopped = true;
    clear();
    doc?.removeEventListener?.("visibilitychange", onVis);
    if (nativeVisible) globalThis.removeEventListener?.("focus", onFocus);
  };
}

/** Open Codex in its own terminal window, where it asks the user to review the hooks it has not trusted yet (#573). */
export function openCodex() {
  return inApp ? invokeTauri("open_codex") : Promise.resolve();
}

/** Dock the non-movable mini info bubble to the taskbar work area and show it, destroying the full window. */
export function showMini() {
  return inApp ? invokeTauri("show_mini") : Promise.resolve();
}

/** Open the full window (creating it on demand) at `route`, or at the last active view when omitted, destroying mini. */
export function showMain(route = null) {
  return inApp ? invokeTauri("show_main", { route }) : Promise.resolve();
}

/** Swap between the full window and mini mode. Outside the app (screenshots), the page just changes route. */
export async function switchTo(target, route = null) {
  if (!inApp) {
    const q = location.hash.includes("?") ? "?" + location.hash.split("?")[1] : "";
    location.hash = `/${target === "mini" ? "mini" : (route ?? "overview")}${q}`;
    return;
  }
  if (target === "mini") {
    await showMini();
    return;
  }
  await showMain(route);
}

/** Open the compact Quick Palette window (centered on the active monitor). Outside the app, navigates to `#/palette`. */
export function showPalette() {
  if (inApp) return invokeTauri("show_palette");
  const q = location.hash.includes("?") ? "?" + location.hash.split("?")[1] : location.search || "";
  location.hash = `/palette${q}`;
  return Promise.resolve();
}

/** Close and destroy the Quick Palette window so WebView2 releases back to tray RAM. */
export function closePalette() {
  if (inApp) return invokeTauri("close_palette");
  const q = location.hash.includes("?") ? "?" + location.hash.split("?")[1] : location.search || "";
  location.hash = `/overview${q}`;
  return Promise.resolve();
}

let mockHotkeyEnabled = false;
let mockMemorySeq = 319;

/** Read the opt-in global Ctrl+Shift+Space hotkey status (always off by default). */
export function getQuickPaletteHotkey() {
  if (inApp) return invokeTauri("get_quick_palette_hotkey");
  if (!MOCK) return Promise.reject("ENGINE_MISSING");
  const mockState = getMockState();
  if (mockState === "off") {
    return Promise.resolve({
      enabled: false,
      registered: false,
      supported: true,
      shortcut: "Ctrl+Shift+Space",
      locked: true,
      reason: "global hotkeys are disabled on managed laptops",
      error: null,
    });
  }
  return Promise.resolve({
    enabled: mockHotkeyEnabled,
    registered: mockHotkeyEnabled,
    supported: true,
    shortcut: "Ctrl+Shift+Space",
    locked: false,
    reason: null,
    error: null,
  });
}

/** Toggle the opt-in global Ctrl+Shift+Space hotkey, registering or unregistering cleanly with the OS. */
export function setQuickPaletteHotkey(enabled) {
  if (inApp) return invokeTauri("set_quick_palette_hotkey", { enabled: Boolean(enabled) });
  if (!MOCK) return Promise.reject("ENGINE_MISSING");
  const mockState = getMockState();
  if (mockState === "off") {
    return Promise.reject("`launcher.quick_palette_hotkey` is set by your company policy: global hotkeys are disabled on managed laptops");
  }
  mockHotkeyEnabled = Boolean(enabled);
  return Promise.resolve({
    enabled: mockHotkeyEnabled,
    registered: mockHotkeyEnabled,
    supported: true,
    shortcut: "Ctrl+Shift+Space",
    locked: false,
    reason: null,
    error: null,
  });
}

/** Save one quick-captured memory through the Footnote engine without blocking the UI. */
export function rememberMemory({ text, scope = "global", kind = "fact", tags = [] }) {
  const run = inApp
    ? invokeTauri("remember_memory", { text, scope, kind, tags })
    : !MOCK ? Promise.reject("ENGINE_MISSING") : (() => {
        const mockState = getMockState();
        if (mockState === "loading") return new Promise(() => {});
        if (mockState === "missing") return Promise.reject("ENGINE_MISSING");
        if (mockState) {
          const clean = String(text ?? "").trim();
          if (!clean) return Promise.reject("memory text cannot be empty");
          const delay = getMockDelay();
          const id = mockMemorySeq++;
          const today = new Date().toISOString().slice(0, 10);
          const result = {
            stored: [{ id, kind, scope, text: clean, observed_at: today, tags }],
            duplicates: 0,
          };
          return delay > 0 ? new Promise((resolve) => setTimeout(() => resolve(result), delay)) : Promise.resolve(result);
        }
        return Promise.reject("ENGINE_MISSING");
      })();
  return run.then((res) => {
    invalidateCache(["memory", "status", "activity", "projects"]);
    return res;
  });
}

/** Remember the active screen in Rust state so reopening from the tray restores it. */
export function setLastRoute(route) {
  return inApp ? invokeTauri("set_last_route", { route }) : Promise.resolve();
}

/** Signal first paint to the Rust host for reopen latency instrumentation. */
export function reportReady() {
  return inApp ? invokeTauri("report_ready") : Promise.resolve();
}

/** Open the support page ("issues") or mail ("email") outside the window. */
export function openSupport(to) {
  return inApp ? invokeTauri("open_support", { to }) : Promise.resolve();
}

/** Open the folder of an agent's pending skill change in the file manager. The app asks the engine for the folder; the
 * page only names the skill. */
export function openSkillFolder(name, scope) {
  return inApp ? invokeTauri("open_skill_folder", { name, project: scope === "global" ? null : scope }) : Promise.resolve();
}

/** Open a measurement section (`BENCHMARKS.md` or `BENCHMARKS.md#<anchor>`) on the project's site; the app checks the path. */
export function openReceipt(path) {
  return inApp ? invokeTauri("open_receipt", { path }) : Promise.resolve();
}

/** Open a project's folder in the file manager. The app opens it only when the engine's project list names it. */
export function openProjectFolder(path) {
  return inApp ? invokeTauri("open_project_folder", { path }) : Promise.resolve();
}

/** One level of the app's folder browser: `null` gives drives and user folder; `opts` is `true` for `.gguf` or an extension list. */
export async function browseFolders(path, opts = false) {
  const params = Array.isArray(opts)
    ? { path, extensions: opts }
    : { path, gguf: Boolean(opts) };
  if (inApp) return invokeTauri("browse_folders", params);
  if (!MOCK || !getMockState()) return Promise.reject("ENGINE_MISSING");
  const { mockFolders } = await loadFixtures();
  return mockFolders(path, opts);
}

/** Open a licence's text on the web: only the licences the app knows (`mit`, `apache-2.0`, `cc-by-nc-4.0`). */
export function openLicense(id) {
  return inApp ? invokeTauri("open_support", { to: `license:${id}` }) : Promise.resolve();
}

const mockInstallUpdate = async () => ({ up_to_date: true });

async function invokeWithDownloadConfirm(command, {
  invoke,
  ask = (message) => globalThis.confirm(message),
  prompt,
  declined,
}) {
  let res = await invoke(command);
  if (res?.download_active) {
    if (!(await ask(prompt))) {
      throw declined;
    }
    res = await invoke(command, { confirmed: true });
  }
  return res;
}

/** Download the latest release's installer (checked against its SHA-256), run it, and close: the app does the work and
 * the page never names a file. Resolves `{ up_to_date: true }` when there is nothing newer. Asks before an update
 * cancels a running download, and rejects when the user declines. */
export async function installUpdate({
  invoke = inApp ? invokeTauri : mockInstallUpdate,
  ask = (message) => globalThis.confirm(message),
} = {}) {
  return invokeWithDownloadConfirm("install_update", {
    invoke,
    ask,
    prompt: "A download is still running. Updating Footnote cancels it. Update anyway?",
    declined: "Footnote did not update: the download is still running.",
  });
}

export function getUpdateError() {
  return inApp ? invokeTauri("get_update_error") : Promise.resolve(null);
}

export function dismissUpdateError() {
  return inApp ? invokeTauri("dismiss_update_error") : Promise.resolve();
}

const mockRestart = async () => ({ stopped: 0, removed_pending_addon: false, resumed_docs: false, live_worker_blocks_restart: false });

/** Stop any running Footnote daemon/embedding worker and restart the launcher cleanly (#677). Asks before a restart
 * cancels a running download, and rejects when the app did not restart. */
export async function restartApp({
  invoke = inApp ? invokeTauri : mockRestart,
  ask = (message) => globalThis.confirm(message),
} = {}) {
  const res = await invokeWithDownloadConfirm("restart_app", {
    invoke,
    ask,
    prompt: "A download is still running. Restarting Footnote cancels it. Restart anyway?",
    declined: "Footnote did not restart: the download is still running.",
  });
  if (res?.live_worker_blocks_restart) {
    throw "A Footnote worker is still running, so Footnote did not restart. Close the agents using it, then try again.";
  }
  return res;
}

/** Stop the model, GPU add-on or plugin download in progress (the window keeps at most one). */
export function cancelInstall() {
  return inApp ? invokeTauri("cancel_install") : Promise.resolve(true);
}

/** Run several engine reads at once; resolves to { data, errors, error }. Pass `{ force: true }` to bypass cache. */
export async function load(reads, { force = false } = {}) {
  const fn = force ? footnoteFresh : footnote;
  const settled = await Promise.allSettled(reads.map((r) => fn(...r)));
  const data = settled.map((r) => (r.status === "fulfilled" ? r.value : undefined));
  const errors = settled.map((r) => (r.status === "rejected" ? String(r.reason) : undefined));
  const hasSuccess = settled.some((r) => r.status === "fulfilled");
  const firstError = errors.find(Boolean);
  if (!hasSuccess && firstError) return { error: firstError, errors };
  if (firstError) return { data, errors, error: firstError };
  return { data };
}

/** `today`, `yesterday`, or a short date, from a local `YYYY-MM-DD`. */
export function seen(iso, now = new Date()) {
  const day = (d) => `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, "0")}-${String(d.getDate()).padStart(2, "0")}`;
  if (iso === day(now)) return "today";
  const y = new Date(now);
  y.setDate(now.getDate() - 1);
  return iso === day(y) ? "yesterday" : shortDate(iso);
}

export const AGENTS = {
  "claude-code": "Claude Code",
  codex: "Codex",
  grok: "Grok",
  "deepseek-harness": "DeepSeek Harness",
  antigravity: "Antigravity",
};

export const mb = (bytes) => `${num(Math.round(bytes / 1e6))} MB`;
