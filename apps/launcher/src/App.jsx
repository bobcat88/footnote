import "./shell.css";
import { Suspense, lazy, useCallback, useEffect, useRef, useState } from "react";
import { getCurrentWindow } from "@tauri-apps/api/window";
import {
  Activity as ActivityIcon,
  BarChart3,
  BookOpen,
  Brain,
  Building2,
  Check,
  CircleAlert,
  Command,
  Copy,
  Cpu,
  FolderGit2,
  GitCommitHorizontal,
  GitFork,
  Inbox,
  LayoutDashboard,
  Lock,
  Minimize2,
  Minus,
  Download,
  PanelLeftClose,
  PanelLeftOpen,
  Plug,
  Settings2,
  Wrench,
  RefreshCw,
  RotateCw,
  Search as SearchIcon,
  Sparkles,
  Square,
  Webhook,
  X,
} from "lucide-react";
import ActivityWeek from "./ActivityWeek.jsx";
import Sidebar from "./Sidebar.jsx";
import Overview, { Problem, useUpdatedNote } from "./Overview.jsx";
import { handleRovingKey } from "./Palette.jsx";
import { buildRailKpis, nextRailKpiId } from "./railKpi.js";
import { AGENTS, footnote, footnoteRecent, SUMMARY_FRESH_MS, dismissUpdateError, getUpdateError, getQuickPaletteHotkey, inApp, installUpdate, load, mb, num, openCodex, openSupport, pollVisible, reportReady, setLastRoute, setQuickPaletteHotkey, shortDate, showPalette, switchTo } from "./data.js";
import {
  NAV_GROUPS,
  SCREENS,
  SETUP_ITEMS,
  countInboxPending,
  hotkeyTarget,
  parseLauncherRoute,
  resolveLauncherRoute,
} from "./nav.js";
import { INBOX_READS, readInbox, resolveInboxTab } from "./reviewInbox.js";
import { formatRoute, loadLastRoute, saveLastRoute } from "./route.js";
import { UPDATE_CHECK_KEY, UPDATE_CHECK_EVENT, announceUpdateCheck, autoCheckOn, checkFailed, holdsUpdate, idleUpdateTip, updateCheckToast } from "./updateCheck.js";
import { PALETTES, Scroll, Switch, Tip, Toasts, clip, toast, usePalette, useSpotlight } from "./ui.jsx";
import { whatsNew } from "./whatsNew.js";

const Code = lazy(() => import("./Code.jsx"));
const Enterprise = lazy(() => import("./Enterprise.jsx"));
const Library = lazy(() => import("./Library.jsx"));
const Memory = lazy(() => import("./Memory.jsx"));
const ReviewInbox = lazy(() => import("./ReviewInbox.jsx"));
const Search = lazy(() => import("./Search.jsx"));
const Skills = lazy(() => import("./Skills.jsx"));
const Usage = lazy(() => import("./Usage.jsx"));
const ProjectsScreen = lazy(() => import("./Projects.jsx"));
const Models = lazy(() => import("./Models.jsx"));
const Plugins = lazy(() => import("./Plugins.jsx"));
const ActivityScreen = lazy(() => import("./Activity.jsx"));

const ALL_SCOPES = ["status", "projects", "activity"];
const SCREEN_SCOPES = {
  overview: ["status", "projects", "activity"],
  inbox: ["status", "projects"],
  projects: ["projects"],
  code: ["status", "projects"],
  library: [],
  models: [],
  plugins: [],
  memory: [],
  activity: [],
  search: [],
  usage: [],
  skills: [],
  enterprise: [],
};
const SIDEBAR_KEY = "footnote.sidebar.collapsed";

function screenScopeError(screen, scopeErrors) {
  const errors = Array.isArray(scopeErrors) ? scopeErrors : [];
  if (errors.some((e) => e === "ENGINE_MISSING")) return "ENGINE_MISSING";
  const required = SCREEN_SCOPES[screen] ?? ALL_SCOPES;
  for (const scope of required) {
    const idx = ALL_SCOPES.indexOf(scope);
    if (idx >= 0 && errors[idx]) return errors[idx];
  }
  return null;
}

function readFlag(key) {
  try {
    return localStorage.getItem(key) === "1";
  } catch {
    return false;
  }
}

/** `#/code/symbol?mock=1` -> ["code", "symbol"]. */
const route = () => parseLauncherRoute(location.hash);

/** Start native window drag when clicking empty titlebar space (buttons/inputs keep their own clicks). */
function onDragMouseDown(e) {
  if (!inApp || e.button !== 0) return;
  if (e.target.closest("button, a, input, select, textarea, [role='button']")) return;
  getCurrentWindow().startDragging().catch(() => {});
}

function onTitleDoubleClick(e) {
  if (!inApp) return;
  if (e.target.closest("button, a, input, select, textarea, [role='button']")) return;
  getCurrentWindow().toggleMaximize().catch(() => {});
}

export default function App({ loadScopes = load, readRecent = footnoteRecent, SkillsView = Skills, readUpdateError = getUpdateError } = {}) {
  const [[screen, view], setScreen] = useState(() => resolveLauncherRoute(location.hash, loadLastRoute()));
  const [inboxTick, setInboxTick] = useState(0);
  const [inboxSummary, setInboxSummary] = useState(null);
  const [state, setState] = useState({ loading: true, scopeErrors: [undefined, undefined, undefined] });
  const refreshSeqRef = useRef(0);
  const slotSeqRef = useRef([0, 0, 0]);
  const inFlightRef = useRef(0);
  const initialLoadDoneRef = useRef(false);
  const [maximized, setMaximized] = useState(false);
  const [collapsed, setCollapsed] = useState(() => readFlag(SIDEBAR_KEY));
  const [updateError, setUpdateError] = useState(null);

  useEffect(() => {
    let live = true;
    readUpdateError().then((error) => { if (live) setUpdateError(error); }).catch(() => {});
    return () => { live = false; };
  }, [readUpdateError]);

  useEffect(() => {
    const r = formatRoute(screen, view);
    saveLastRoute(r);
    setLastRoute(r).catch(() => {});
  }, [screen, view]);

  useEffect(() => {
    if (!inApp) return;
    const id = requestAnimationFrame(() => { reportReady().catch(() => {}); });
    return () => cancelAnimationFrame(id);
  }, []);

  const toggleSidebar = useCallback(() => {
    setCollapsed((c) => {
      const next = !c;
      try {
        localStorage.setItem(SIDEBAR_KEY, next ? "1" : "0");
      } catch {
        /* ignore: localStorage unavailable */
      }
      return next;
    });
  }, []);

  const refresh = useCallback(async (scopes = ALL_SCOPES, { force = true } = {}) => {
    const list = Array.isArray(scopes) && scopes.length ? scopes : ALL_SCOPES;
    const indices = list.map((s) => ALL_SCOPES.indexOf(s)).filter((i) => i >= 0);
    const targetIndices = indices.length ? indices : [0, 1, 2];
    const reads = targetIndices.map((i) => [ALL_SCOPES[i]]);
    const seq = ++refreshSeqRef.current;
    for (const slotIdx of targetIndices) slotSeqRef.current[slotIdx] = seq;
    inFlightRef.current += 1;
    setState((s) => ({ ...s, loading: true }));
    let r;
    try {
      r = await loadScopes(reads, { force });
    } catch (e) {
      const error = String(e);
      r = { error, errors: targetIndices.map(() => error) };
    } finally {
      inFlightRef.current = Math.max(0, inFlightRef.current - 1);
    }
    const isLatest = seq === refreshSeqRef.current;
    setState((s) => {
      const nextData = Array.isArray(s.data) ? [...s.data] : [undefined, undefined, undefined];
      const nextErrors = Array.isArray(s.scopeErrors) ? [...s.scopeErrors] : [undefined, undefined, undefined];
      let applied = false;
      targetIndices.forEach((slotIdx, k) => {
        if (slotSeqRef.current[slotIdx] === seq) {
          const scopeErr = r.errors ? r.errors[k] : r.error;
          if (scopeErr) {
            nextErrors[slotIdx] = scopeErr;
          } else {
            nextData[slotIdx] = r.data?.[k];
            nextErrors[slotIdx] = undefined;
          }
          applied = true;
        }
      });
      if (!applied && !isLatest) {
        return inFlightRef.current === 0 && s.loading ? { ...s, loading: false } : s;
      }
      return {
        loading: inFlightRef.current > 0,
        data: nextData,
        scopeErrors: nextErrors,
      };
    });
    if (targetIndices.length === ALL_SCOPES.length) initialLoadDoneRef.current = true;
    if (initialLoadDoneRef.current) setInboxTick((t) => t + 1);
  }, [loadScopes]);
  useEffect(() => {
    refresh(ALL_SCOPES, { force: false });
  }, [refresh]);
  useEffect(() => {
    const on = () => setScreen(route());
    addEventListener("hashchange", on);
    return () => removeEventListener("hashchange", on);
  }, []);
  useEffect(() => {
    if (!inApp) return;
    const win = getCurrentWindow();
    win.isMaximized().then(setMaximized).catch(() => {});
    const unlisten = win.onResized(() => {
      win.isMaximized().then(setMaximized).catch(() => {});
    });
    return () => { unlisten.then((fn) => fn()).catch(() => {}); };
  }, []);

  const go = useCallback((name) => {
    const query = location.hash.includes("?") ? "?" + location.hash.split("?")[1] : "";
    location.hash = `/${name}${query}`;
  }, []);

  // The mini window's cards open a screen here.
  useEffect(() => {
    if (!inApp) return;
    const off = getCurrentWindow().listen("footnote-go", (e) => typeof e.payload === "string" && go(e.payload));
    return () => { off.then((fn) => fn()).catch(() => {}); };
  }, [go]);

  useEffect(() => {
    const onKey = (e) => {
      if ((e.ctrlKey || e.metaKey) && e.shiftKey && !e.altKey && e.code === "Space") {
        e.preventDefault();
        showPalette().catch(() => {});
        return;
      }
      if (!(e.ctrlKey || e.metaKey) || e.altKey || e.shiftKey) return;
      if (e.target?.closest?.("input, textarea, select, [contenteditable='true']")) return;
      const k = e.key.toLowerCase();
      if (k === "b") {
        e.preventDefault();
        toggleSidebar();
      } else {
        const target = hotkeyTarget(e.key);
        if (target) {
          e.preventDefault();
          go(target);
        }
      }
    };
    addEventListener("keydown", onKey);
    return () => removeEventListener("keydown", onKey);
  }, [go, toggleSidebar]);

  const [status, projects, activity] = state.data ?? [];
  useEffect(() => {
    // Wait for the first status/projects/activity read so cold start runs 3 engine calls, then 5, not 8 at once.
    if (inboxTick === 0) return;
    let live = true;
    const reads = INBOX_READS.filter(([key]) => key !== "skillsList");
    readInbox((...args) => readRecent(SUMMARY_FRESH_MS, ...args), reads).then(({ values }) => {
      // A failed read keeps the last good value; the badge stays blank until `memory-review` has answered (#569).
      if (live) setInboxSummary((prev) => ({ ...prev, ...values }));
    });
    return () => {
      live = false;
    };
  }, [inboxTick, readRecent]);

  const inboxCounts =
    inboxSummary?.review != null ? countInboxPending({ ...inboxSummary, projects, status }) : null;
  const meta = SCREENS[screen];
  const screenError = screenScopeError(screen, state.scopeErrors);
  useSpotlight();
  useUpdatedNote(status);

  return (
    <div className={`app${collapsed ? " is-collapsed" : ""}`}>
      <header className="top" data-tauri-drag-region onMouseDown={onDragMouseDown} onDoubleClick={onTitleDoubleClick}>
        <div className="top-brand">
          <BrandMenu version={status?.version} />
          <Tip tip={collapsed ? "Expand sidebar (Ctrl+B)" : "Collapse sidebar (Ctrl+B)"} side="bottom">
            <button
              type="button"
              className="ic-btn top-ctl"
              onClick={toggleSidebar}
              aria-label={collapsed ? "Expand sidebar" : "Collapse sidebar"}
              aria-expanded={!collapsed}
            >
              {collapsed ? <PanelLeftOpen size={15} strokeWidth={1.75} aria-hidden="true" /> : <PanelLeftClose size={15} strokeWidth={1.75} aria-hidden="true" />}
            </button>
          </Tip>
        </div>
        <div className="top-title">
          <h1>{meta.title}</h1>
          {meta.note && <span className="top-note">· {meta.note}</span>}
        </div>
        <div className="end">
          <Tip tip="Quick Palette (search & capture)" side="bottom">
            <button type="button" className="ic-btn top-ctl" onClick={() => showPalette().catch(() => {})} aria-label="Open Quick Palette">
              <Command size={15} strokeWidth={1.75} aria-hidden="true" />
            </button>
          </Tip>
          <Tip tip="Mini window" side="bottom">
            <button type="button" className="ic-btn top-ctl" onClick={() => switchTo("mini")} aria-label="Switch to the mini window">
              <Minimize2 size={15} strokeWidth={1.75} aria-hidden="true" />
            </button>
          </Tip>
          <Tip tip={state.loading ? "Reading…" : "Refresh"} side="bottom">
            <button type="button" className="ic-btn top-ctl" onClick={() => refresh()} disabled={state.loading} aria-label="Refresh data">
              <RefreshCw size={15} strokeWidth={1.75} className={state.loading ? "spin" : ""} aria-hidden="true" />
            </button>
          </Tip>
          <WindowControls maximized={maximized} />
        </div>
      </header>
      <div className="shell">
        <Sidebar
          status={status}
          projects={projects}
          inboxCounts={inboxCounts}
          screen={screen}
          go={go}
          collapsed={collapsed}
          options={<Options version={status?.version} />}
          updater={<Updater version={status?.version} />}
        />
        <main className="viewport">
          <Scroll label={meta.title} key={screen}>
          {updateError && <div className="inbox-error card surface sq" role="alert">
            <p>Footnote update {updateError.version} failed ({updateError.exit_code == null ? "the installer could not start" : `installer exit code ${updateError.exit_code}`}). Please try the update again.</p>
            <button type="button" className="btn" onClick={() => dismissUpdateError().then(() => setUpdateError(null)).catch(() => toast("Could not dismiss update error"))}>Dismiss</button>
          </div>}
          <Suspense fallback={<div className="body"><span className="skel big" /><span className="skel" /></div>}>
          {screen === "enterprise" ? (
            <Enterprise />
          ) : screenError ? (
            <Problem error={screenError} retry={() => refresh()} />
          ) : screen === "inbox" ? (
            <ReviewInbox initialTab={resolveInboxTab(view)} status={status} projects={projects} go={go} refresh={refresh} />
          ) : screen === "projects" ? (
            <ProjectsScreen projects={projects} refresh={refresh} />
          ) : screen === "models" ? (
            <Models refresh={refresh} memories={status?.products?.memory?.memories} />
          ) : screen === "plugins" ? (
            <Plugins />
          ) : screen === "memory" ? (
            <Memory refresh={refresh} />
          ) : screen === "library" ? (
            <Library status={status} refresh={refresh} />
          ) : screen === "activity" ? (
            <ActivityScreen />
          ) : screen === "search" ? (
            <Search />
          ) : screen === "usage" ? (
            <Usage />
          ) : screen === "skills" ? (
            <SkillsView onChange={() => refresh(["status"])} />
          ) : screen === "code" ? (
            <Code projects={projects} status={status} view={["symbol", "layers", "impact", "dead", "io"].includes(view) ? view : "map"} go={(v) => go(`code/${v}`)} onRefresh={refresh} />
          ) : (
            <Overview status={status} projects={projects} activity={activity} refresh={refresh} go={go} />
          )}
          </Suspense>
          </Scroll>
        </main>
      </div>
      <Toasts />
    </div>
  );
}

/** Options, from the gear at the foot of the sidebar: the palette (both windows follow it), the opt-in global Quick
 * Palette shortcut (off by default), the version, and help. */
export function Options({ version, readHotkey = getQuickPaletteHotkey, run = footnote, writeHotkey = setQuickPaletteHotkey }) {
  const [palette, choose] = usePalette();
  const [hotkey, setHotkey] = useState({ enabled: false, registered: false, supported: true, shortcut: "Ctrl+Shift+Space", locked: false, reason: null, error: null, unknown: false });
  const [hkBusy, setHkBusy] = useState(false);
  const [autoUpd, setAutoUpd] = useState({ value: true, locked: false, reason: null, error: null });
  const [autoBusy, setAutoBusy] = useState(false);
  const [hkLoading, setHkLoading] = useState(true);
  const [autoLoading, setAutoLoading] = useState(true);
  const menu = useRef(null);
  const readGeneration = useRef(0);
  const loadHotkey = useCallback((generation) => {
    setHkLoading(true);
    readHotkey().then((s) => { if (generation === readGeneration.current && s) setHotkey((prev) => ({ ...prev, ...s })); }, () => {})
      .finally(() => { if (generation === readGeneration.current) setHkLoading(false); });
  }, [readHotkey]);
  const loadAutoUpd = useCallback((generation) => {
    setAutoLoading(true);
    run("config", "get", UPDATE_CHECK_KEY).then((o) => { if (generation === readGeneration.current) setAutoUpd((prev) => ({ ...prev, value: autoCheckOn(o), locked: Boolean(o?.locked), reason: o?.reason ?? null })); }, () => {})
      .finally(() => { if (generation === readGeneration.current) setAutoLoading(false); });
  }, [run]);
  const onToggle = (e) => {
    if (e.newState === "open") {
      const generation = ++readGeneration.current;
      loadHotkey(generation);
      loadAutoUpd(generation);
      requestAnimationFrame(() => menu.current?.querySelector("[aria-checked='true']")?.focus());
    }
  };
  const flipHotkey = async (next) => {
    setHkBusy(true);
    try {
      const updated = await writeHotkey(next);
      setHotkey((prev) => ({ ...prev, ...updated, error: null }));
      toast(next ? `Global Quick Palette enabled (${updated.shortcut})` : "Global Quick Palette shortcut off");
    } catch (e) {
      setHotkey((prev) => ({ ...prev, error: String(e) }));
    } finally {
      setHkBusy(false);
    }
  };
  const flipAutoUpd = async (next) => {
    setAutoBusy(true);
    try {
      await run("config", "set", UPDATE_CHECK_KEY, next ? "true" : "false");
      setAutoUpd((prev) => ({ ...prev, value: next, error: null }));
      announceUpdateCheck(next);
      toast(updateCheckToast(next));
    } catch (e) {
      setAutoUpd((prev) => ({ ...prev, error: String(e) }));
    } finally {
      setAutoBusy(false);
    }
  };
  return (
    <>
      <Tip tip="Options" side="right">
        <button type="button" className="ic-btn anchor-self" popoverTarget="options" aria-label="Options" aria-haspopup="dialog"
          style={{ "--anchor": "--options" }}>
          <Settings2 size={15} strokeWidth={1.75} aria-hidden="true" />
        </button>
      </Tip>
      <div ref={menu} id="options" popover="auto" role="dialog" aria-label="Options" className="menu options lglass"
        style={{ "--anchor": "--options" }} onToggle={onToggle}>
        <div className="menu-title">Palette · {PALETTES.find((p) => p.id === palette)?.name}</div>
        <div
          className="swatches"
          role="radiogroup"
          aria-label="Palette"
          onKeyDown={(e) => handleRovingKey(e, PALETTES.map((p) => p.id), palette, choose, '[role="radio"]')}
        >
          {PALETTES.map((p) => (
            <button key={p.id} type="button" role="radio" aria-checked={palette === p.id} aria-label={p.name} className="swatch"
              tabIndex={palette === p.id ? 0 : -1} data-swatch={p.id} onClick={() => choose(p.id)}>
              {palette === p.id && <Check size={13} strokeWidth={2.6} aria-hidden="true" />}
            </button>
          ))}
        </div>
        <div className="menu-title">Quick Palette</div>
        <div className="opt-hotkey">
          <div className="opt-hotkey-row">
            <div className="opt-hotkey-copy">
              <span>Global shortcut</span>
              <span className="mono dimmed">{hotkey.shortcut}</span>
            </div>
            {hotkey.locked ? (
              <span className="opt-lock" title={hotkey.reason ?? "Locked by policy"}>
                <Lock size={12} strokeWidth={2} aria-hidden="true" />
                <span>Off</span>
              </span>
            ) : (
              <Switch
                checked={Boolean(hotkey.enabled)}
                label={`Global Quick Palette shortcut (${hotkey.shortcut})`}
                disabled={hkBusy || hkLoading || !hotkey.supported || hotkey.unknown}
                onChange={flipHotkey}
              />
            )}
          </div>
          {hotkey.locked && hotkey.reason && <p className="small warn">{hotkey.reason}</p>}
          {hotkey.enabled && !hotkey.registered && (
            <p className="small warn" role="alert">
              Shortcut {hotkey.shortcut} is enabled but not registered{hotkey.error ? `: ${hotkey.error}` : "."}
            </p>
          )}
          {(!hotkey.enabled || hotkey.registered) && hotkey.error && (
            <p className="small warn" role="alert">{hotkey.error}</p>
          )}
          {!hotkey.supported && <p className="small dimmed">Global shortcut is available on Windows.</p>}
          <button
            type="button"
            className="help-link small"
            onClick={() => { menu.current?.hidePopover?.(); showPalette().catch(() => {}); }}
          >
            Open Quick Palette now
          </button>
        </div>
        <div className="menu-title">Footnote One</div>
        <div className="upd">
          <div className="upd-line"><span className="dimmed">Version</span><b className="mono">{version ?? "–"}</b></div>
          <div className="opt-hotkey-row">
            <div className="opt-hotkey-copy">
              <span>Check for updates automatically</span>
            </div>
            {autoUpd.locked ? (
              <span className="opt-lock" title={autoUpd.reason ?? "Locked by policy"}>
                <Lock size={12} strokeWidth={2} aria-hidden="true" />
                <span>{autoUpd.value ? "On" : "Off"}</span>
              </span>
            ) : (
              <Switch checked={autoUpd.value} label="Check for updates automatically" disabled={autoBusy || autoLoading} onChange={flipAutoUpd} />
            )}
          </div>
          {autoUpd.locked && autoUpd.reason && <p className="small warn">{autoUpd.reason}</p>}
          {autoUpd.error && <p className="small warn" role="alert">{autoUpd.error}</p>}
          <span className="small">
            <button type="button" className="help-link" onClick={() => openSupport("install")}>Release notes</button>
            {" · "}
            <button type="button" className="help-link" onClick={() => openSupport("issues")}>Report an issue</button>
            {" · "}
            <button type="button" className="help-link" onClick={() => openSupport("email")}>Email</button>
          </span>
        </div>
      </div>
    </>
  );
}

const SIX_HOURS = 6 * 3600 * 1000;
const ago = (iso) => {
  const m = Math.max(0, Math.round((Date.now() - Date.parse(iso)) / 60000));
  return m < 60 ? `${m}m ago` : m < 1440 ? `${Math.round(m / 60)}h ago` : `${Math.round(m / 1440)}d ago`;
};

const bold = (t) => t.split(/\*\*(.+?)\*\*/g).map((part, i) => (i % 2 ? <b key={i}>{part}</b> : part));

/** The update button (T3 Code's flow): a sync mark that checks GitLab's latest release, a download mark with "what's new"
 * on hover when one is newer, a ring while it downloads and verifies, then "restart to update", which installs without
 * any window and reopens Footnote. It checks at start and every six hours (unless `launcher.update_check` is off): one request
 * to GitLab's releases, nothing sent. Clicking the button always checks. */
export function Updater({ version, exec = footnote, install = installUpdate }) {
  const [u, setU] = useState({ state: "idle" }); // idle | checking | current | available | downloading | ready | installing | error
  const check = useCallback(() => {
    setU((x) => (holdsUpdate(x.state) ? x : { ...x, state: "checking" }));
    return exec("update", "--check").then(
      (r) => setU((x) => (holdsUpdate(x.state) ? x : { ...r, state: r.newer ? "available" : "current" })),
      (e) => setU((x) => checkFailed(x, e)),
    );
  }, [exec]);
  const [auto, setAuto] = useState(null); // null until `launcher.update_check` is read
  useEffect(() => {
    let live = true;
    exec("config", "get", UPDATE_CHECK_KEY).then((o) => live && setAuto(autoCheckOn(o)), () => live && setAuto(true));
    const onChange = (e) => setAuto(Boolean(e.detail?.value));
    window.addEventListener(UPDATE_CHECK_EVENT, onChange);
    return () => { live = false; window.removeEventListener(UPDATE_CHECK_EVENT, onChange); };
  }, []);
  useEffect(() => {
    if (!auto) return undefined;
    let stop = () => {};
    const first = setTimeout(() => { stop = pollVisible(check, SIX_HOURS, { immediate: true, nativeVisible: true }); }, 4000);
    return () => { clearTimeout(first); stop(); };
  }, [auto, check]);
  useEffect(() => {
    if (u.state !== "downloading") return;
    let active = true;
    const stop = pollVisible(
      () =>
        footnote("jobs").then((j) => {
          if (!active) return;
          const job = (j.jobs ?? []).find((x) => x.kind === "update.download" && x.state === "running");
          if (job?.total) setU((x) => (x.state === "downloading" ? { ...x, pct: Math.min(99, Math.round((100 * job.done) / job.total)) } : x));
        }, () => {}),
      400,
      { nativeVisible: true },
    );
    return () => {
      active = false;
      stop();
    };
  }, [u.state]);
  const download = () => {
    setU((x) => ({ ...x, state: "downloading", pct: 0 }));
    exec("update", "--download").then(
      (r) => setU((x) => (r.up_to_date ? { ...x, state: "current" } : { ...x, state: "ready", pct: 100 })),
      (e) => setU((x) => ({ ...x, state: "error", error: String(e), retry: "download" })),
    );
  };
  const restart = () => {
    setU((x) => ({ ...x, state: "installing" }));
    install().then(
      (r) => r?.up_to_date && setU((x) => ({ ...x, state: "current" })),
      (e) => {
        if (String(e).includes("download is still running")) {
          setU((x) => ({ ...x, state: "ready" }));
          return;
        }
        setU((x) => ({ ...x, state: "error", error: String(e), retry: "download" }));
      },
    );
  };
  const notes = whatsNew(u.notes);
  const card = (title) => (
    <span className="upd-card">
      <b className="upd-title">{title}</b>
      <span className="dimmed mono small">{u.latest}{u.published_at ? ` · ${ago(u.published_at)}` : ""}</span>
      {notes.shown.length > 0 && <ul>{notes.shown.map((n, i) => <li key={i}>{bold(n)}</li>)}</ul>}
      {notes.more > 0 && <span className="small"><b>Plus {notes.more} more changes.</b></span>}
    </span>
  );
  const view = {
    idle: { Icon: RefreshCw, tip: idleUpdateTip(version, auto !== false), act: check },
    checking: { Icon: RefreshCw, tip: "Checking GitLab for a newer release…", spin: true },
    current: { Icon: RefreshCw, tip: `Up to date · ${u.latest ?? version ?? ""}. Click to check again.`, act: check, badge: "ok" },
    available: { Icon: Download, tip: card("Update ready to download"), act: download, badge: "new", on: true },
    downloading: { Icon: Download, tip: `Downloading and verifying ${u.latest} · ${u.pct ?? 0}%`, ring: true, on: true },
    ready: { Icon: RotateCw, tip: card("Restart Footnote to update"), act: restart, badge: "ok", on: true },
    installing: { Icon: RefreshCw, tip: "Installing. Footnote closes and reopens by itself.", spin: true, on: true },
    error: { Icon: CircleAlert, tip: `${clip(u.error, 120)} Click to try again.`, act: u.retry === "download" ? download : check, warn: true },
  }[u.state];
  return (
    <Tip tip={view.tip} side="right">
      <button type="button" className={`ic-btn upd-btn${view.on ? " on" : ""}${view.warn ? " warn" : ""}`} onClick={view.act}
        disabled={!view.act} aria-label={typeof view.tip === "string" ? view.tip : `${u.state === "ready" ? "Restart to update to" : "Download"} ${u.latest}`}>
        <view.Icon size={15} strokeWidth={1.9} className={view.spin ? "spin" : ""} aria-hidden="true" />
        {view.ring && (
          <svg className="upd-ring" viewBox="0 0 30 30" aria-hidden="true">
            <rect x="1.5" y="1.5" width="27" height="27" rx="9" pathLength="100" className="track" />
            <rect x="1.5" y="1.5" width="27" height="27" rx="9" pathLength="100" className="fill"
              style={{ strokeDashoffset: 100 - (u.pct ?? 0) }} />
          </svg>
        )}
        {view.badge === "new" && <span className="badge-dot" aria-hidden="true" />}
        {view.badge === "ok" && u.state === "ready" && <span className="badge-ok" aria-hidden="true"><Check size={8} strokeWidth={4} aria-hidden="true" /></span>}
      </button>
    </Tip>
  );
}

function WindowControls({ maximized }) {
  const minimize = () => inApp && getCurrentWindow().minimize().catch(() => {});
  const toggleMax = () => inApp && getCurrentWindow().toggleMaximize().catch(() => {});
  const close = () => inApp && getCurrentWindow().close().catch(() => {});
  return (
    <div className="win-ctls" aria-label="Window controls">
      <button type="button" className="win-btn" onClick={minimize} aria-label="Minimize" title="Minimize">
        <Minus size={14} strokeWidth={1.75} aria-hidden="true" />
      </button>
      <button type="button" className="win-btn" onClick={toggleMax} aria-label={maximized ? "Restore" : "Maximize"} title={maximized ? "Restore" : "Maximize"}>
        {maximized ? <Copy size={12} strokeWidth={1.75} aria-hidden="true" /> : <Square size={12} strokeWidth={1.75} aria-hidden="true" />}
      </button>
      <button type="button" className="win-btn close" onClick={close} aria-label="Hide to tray" title="Hide to tray">
        <X size={14} strokeWidth={1.75} aria-hidden="true" />
      </button>
    </div>
  );
}

/** Top-left Footnote button: opens a single-item popover proposing only the installed Version. */
function BrandMenu({ version }) {
  const trigger = useRef(null);
  const pop = useRef(null);
  const close = (refocus = true) => {
    pop.current?.hidePopover?.();
    if (refocus) trigger.current?.focus();
  };
  const onToggle = (e) => {
    if (e.newState === "open") {
      requestAnimationFrame(() => pop.current?.querySelector("[role='menuitem']")?.focus());
    }
  };
  const onKeyDown = (e) => {
    if (e.key === "Escape") {
      e.preventDefault();
      close(true);
    }
  };
  const copyVersion = () => {
    if (version) {
      try {
        navigator.clipboard?.writeText(version).catch(() => {});
      } catch {
        /* ignore: clipboard unavailable */
      }
      toast(`Footnote ${version}`);
    }
    close(true);
  };
  return (
    <>
      <button
        ref={trigger}
        type="button"
        className="brand-btn anchor-self"
        popoverTarget="brand-menu"
        aria-haspopup="menu"
        aria-label="Footnote"
        style={{ "--anchor": "--brand-menu" }}
      >
        <span className="lens" aria-hidden="true">1</span>
        <span>Footnote</span>
      </button>
      <div
        ref={pop}
        id="brand-menu"
        popover="auto"
        role="menu"
        aria-label="Footnote"
        className="menu brand-pop lglass"
        style={{ "--anchor": "--brand-menu" }}
        onToggle={onToggle}
        onKeyDown={onKeyDown}
      >
        <button type="button" role="menuitem" className="menu-item brand-ver-item" onClick={copyVersion}>
          <span className="menu-lbl">Version</span>
          <span className="menu-hint">{version ?? "–"}</span>
        </button>
      </div>
    </>
  );
}
