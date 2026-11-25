// Reads from the engine. In the app, through the Tauri `footnote` command (read-only allowlist in src-tauri/src/main.rs).
// In a plain browser, only with `?mock=1&state=ok|empty|missing|loading`: invented sample data for the QLoop screenshots.
import { invoke } from "@tauri-apps/api/core";
import { fixtures, mockFolders } from "./fixtures.js";
import { compactNum, num } from "./format.js";
export { compactNum, num };

export const inApp = typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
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

const mockLeanState = { rules: null, prose: null };
let mockPrunedMissing = false;
const mockSkillState = { rewrite: null, skills: null, synced: false };
const mockLibraryState = { crawler: null, added: [], installed: [] };

export function footnote(...args) {
  if (inApp) return invoke("footnote", { args });
  const mockState = getMockState();
  if (mockState === "loading") return new Promise(() => {});
  if (mockState === "missing") return Promise.reject("ENGINE_MISSING");
  if (mockState === "installing" && args[0] === "models" && args[1] === "install") return new Promise(() => {});
  if (mockState === "gpu_downloading" && args[0] === "gpu" && args[1] === "enable") return new Promise(() => {});
  if (mockState) {
    const key = args.join(" ");
    const set = fixtures[mockState] ?? fixtures.ok;
    if (args[0] === "corpora" && args[1] === "index" && args[2] && mockState !== "off") {
      const folder = String(args[2]);
      if (folder.toLowerCase().includes("empty")) {
        return Promise.reject(`no supported documents found in ${folder}`);
      }
      const slug = folder.replace(/\\/g, "/").split("/").filter(Boolean).pop()?.toLowerCase() || "local-corpus";
      const db = `C:/Users/sample/AppData/Local/footnote/corpora/${slug}.db`;
      if (!mockLibraryState.added.some((c) => c.path === db)) mockLibraryState.added.push({ path: db, exists: true });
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
    // The most specific sample wins (`code-map --root x --block src` before `code-map`).
    const hit = Object.entries(set).filter(([k]) => key === k || key.startsWith(k + " ")).sort((a, b) => b[0].length - a[0].length)[0];
    if (!hit) return Promise.reject(`no sample for: footnote ${key}`);
    const val = structuredClone(hit[1]);
    // As the engine: only rows known to be gone (`exists: false`) are removed; rows it could not check (`null`) stay.
    if (args[0] === "corpora" && args[1] === "prune" && args[2] === "--missing") {
      mockPrunedMissing = true;
      const rows = set.corpora?.corpora ?? [];
      const missing = rows.filter((c) => c.exists === false).map((c) => c.path);
      const unchecked = rows.filter((c) => c.exists == null).length;
      return Promise.resolve({ removed: missing, count: missing.length, unchecked });
    }
    if (args[0] === "corpora" && args.length === 1 && Array.isArray(val?.corpora)) {
      const base = mockPrunedMissing ? val.corpora.filter((c) => c.exists !== false) : val.corpora;
      val.corpora = [...base, ...mockLibraryState.added.filter((a) => !base.some((b) => b.path === a.path))];
    }
    if (args[0] === "docs" && args[1] === "list" && Array.isArray(val?.docs)) {
      val.docs = [...val.docs, ...mockLibraryState.installed.filter((d) => !val.docs.some((b) => b.db === d.db))];
    }
    if (args[0] === "config" && args[1] === "set" && typeof val?.error !== "string" && mockState !== "off") {
      if (args[2] === "memory.lean_rules") mockLeanState.rules = args[3] === "true";
      if (args[2] === "memory.lean_prose") mockLeanState.prose = args[3];
      if (args[2] === "memory.skill_rewrite") mockSkillState.rewrite = args[3] === "true";
      if (args[2] === "memory.skills") mockSkillState.skills = args[3] === "true";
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

/** Open Codex in its own terminal window, where it asks the user to review the hooks it has not trusted yet (#573). */
export function openCodex() {
  return inApp ? invoke("open_codex") : Promise.resolve();
}

/** Dock the non-movable mini info bubble to the taskbar work area and show it, destroying the full window. */
export function showMini() {
  return inApp ? invoke("show_mini") : Promise.resolve();
}

/** Open the full window (creating it on demand) at `route`, or at the last active view when omitted, destroying mini. */
export function showMain(route = null) {
  return inApp ? invoke("show_main", { route }) : Promise.resolve();
}

/** Open the compact Quick Palette window (centered on the active monitor). Outside the app, navigates to `#/palette`. */
export function showPalette() {
  if (inApp) return invoke("show_palette");
  const q = location.hash.includes("?") ? "?" + location.hash.split("?")[1] : location.search || "";
  location.hash = `/palette${q}`;
  return Promise.resolve();
}

/** Close and destroy the Quick Palette window so WebView2 releases back to tray RAM. */
export function closePalette() {
  if (inApp) return invoke("close_palette");
  const q = location.hash.includes("?") ? "?" + location.hash.split("?")[1] : location.search || "";
  location.hash = `/overview${q}`;
  return Promise.resolve();
}

let mockHotkeyEnabled = false;
let mockMemorySeq = 319;

/** Read the opt-in global Ctrl+Shift+Space hotkey status (always off by default). */
export function getQuickPaletteHotkey() {
  if (inApp) return invoke("get_quick_palette_hotkey");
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
  if (inApp) return invoke("set_quick_palette_hotkey", { enabled: Boolean(enabled) });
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
  if (inApp) return invoke("remember_memory", { text, scope, kind, tags });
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
}

/** Remember the active screen in Rust state so reopening from the tray restores it. */
export function setLastRoute(route) {
  return inApp ? invoke("set_last_route", { route }) : Promise.resolve();
}

/** Signal first paint to the Rust host for reopen latency instrumentation. */
export function reportReady() {
  return inApp ? invoke("report_ready") : Promise.resolve();
}

/** Open the support page ("issues") or mail ("email") outside the window. */
export function openSupport(to) {
  return inApp ? invoke("open_support", { to }) : Promise.resolve();
}

/** Open the folder of an agent's pending skill change in the file manager. The app asks the engine for the folder; the
 * page only names the skill. */
export function openSkillFolder(name, scope) {
  return inApp ? invoke("open_skill_folder", { name, project: scope === "global" ? null : scope }) : Promise.resolve();
}

/** Open a measurement section (`BENCHMARKS.md` or `BENCHMARKS.md#<anchor>`) on the project's site; the app checks the path. */
export function openReceipt(path) {
  return inApp ? invoke("open_receipt", { path }) : Promise.resolve();
}

/** Open a project's folder in the file manager. The app opens it only when the engine's project list names it. */
export function openProjectFolder(path) {
  return inApp ? invoke("open_project_folder", { path }) : Promise.resolve();
}

/** One level of the app's folder browser: `null` gives drives and user folder; `opts` is `true` for `.gguf` or an extension list. */
export function browseFolders(path, opts = false) {
  const params = Array.isArray(opts)
    ? { path, extensions: opts }
    : { path, gguf: Boolean(opts) };
  if (inApp) return invoke("browse_folders", params);
  return getMockState() ? Promise.resolve(mockFolders(path, opts)) : Promise.reject("ENGINE_MISSING");
}

/** Open a licence's text on the web: only the licences the app knows (`mit`, `apache-2.0`, `cc-by-nc-4.0`). */
export function openLicense(id) {
  return inApp ? invoke("open_support", { to: `license:${id}` }) : Promise.resolve();
}

/** Download the latest release's installer (checked against its SHA-256), run it, and close: the app does the work and
 * the page never names a file. Resolves `{ up_to_date: true }` when there is nothing newer. */
export function installUpdate() {
  return inApp ? invoke("install_update") : Promise.resolve({ up_to_date: true });
}

/** Stop any running Footnote daemon/embedding worker and restart the launcher cleanly (#677). */
export function restartApp() {
  return inApp ? invoke("restart_app") : Promise.resolve({ restarted: true });
}

/** Stop the model download in progress (the window keeps at most one). */
export function cancelInstall() {
  return inApp ? invoke("cancel_install") : Promise.resolve(true);
}

/** Run several engine reads at once; resolves to { data } or { error }. */
export async function load(reads) {
  try {
    const values = await Promise.all(reads.map((r) => footnote(...r)));
    return { data: values };
  } catch (e) {
    return { error: String(e) };
  }
}

const MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
/** `2026-11-16` as `16 Nov`. */
export const shortDate = (iso) => {
  const [, m, d] = iso.split("-").map(Number);
  return `${d} ${MONTHS[m - 1]}`;
};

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
