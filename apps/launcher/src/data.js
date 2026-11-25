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
    // The most specific sample wins (`code-map --root x --block src` before `code-map`).
    const hit = Object.entries(set).filter(([k]) => key === k || key.startsWith(k + " ")).sort((a, b) => b[0].length - a[0].length)[0];
    if (!hit) return Promise.reject(`no sample for: footnote ${key}`);
    const val = structuredClone(hit[1]);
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

/** One level of the app's folder browser: `null` gives the drives and the user folder; `gguf` also lists `.gguf` files. */
export function browseFolders(path, gguf = false) {
  if (inApp) return invoke("browse_folders", { path, gguf });
  return getMockState() ? Promise.resolve(mockFolders(path, gguf)) : Promise.reject("ENGINE_MISSING");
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
