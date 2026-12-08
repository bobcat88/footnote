import { Suspense, lazy, useCallback, useEffect, useId, useLayoutEffect, useRef, useState } from "react";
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
import { GRID_W, ROW_H, SLOT, buildActivityGrid, hh } from "./activityGrid.js";
import { buildRailKpis, nextRailKpiId } from "./railKpi.js";
import { AGENTS, footnote, footnoteRecent, SUMMARY_FRESH_MS, getQuickPaletteHotkey, inApp, installUpdate, load, mb, num, openCodex, openSupport, pollVisible, reportReady, setLastRoute, setQuickPaletteHotkey, shortDate, showPalette, switchTo } from "./data.js";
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
import { UPDATE_CHECK_KEY, UPDATE_CHECK_EVENT, announceUpdateCheck, autoCheckOn, idleUpdateTip, updateCheckToast } from "./updateCheck.js";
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
const ProjectsScreen = lazy(() => import("./Screens.jsx").then((m) => ({ default: m.Projects })));
const Models = lazy(() => import("./Screens.jsx").then((m) => ({ default: m.Models })));
const Plugins = lazy(() => import("./Plugins.jsx"));
const ActivityScreen = lazy(() => import("./Screens.jsx").then((m) => ({ default: m.Activity })));
const ProjectCard = lazy(() => import("./Screens.jsx").then((m) => ({ default: m.ProjectCard })));

const ALL_SCOPES = ["status", "projects", "activity"];
const SIDEBAR_KEY = "footnote.sidebar.collapsed";
const RAIL_KPI_KEY = "footnote.rail.kpi";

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

export default function App() {
  const [[screen, view], setScreen] = useState(() => resolveLauncherRoute(location.hash, loadLastRoute()));
  const [inboxTick, setInboxTick] = useState(0);
  const [inboxSummary, setInboxSummary] = useState(null);
  const [state, setState] = useState({ loading: true });
  const [maximized, setMaximized] = useState(false);
  const [collapsed, setCollapsed] = useState(() => readFlag(SIDEBAR_KEY));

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
    setState((s) => ({ ...s, loading: true }));
    const r = await load(reads, { force });
    if (r.error) {
      setState((s) => ({ ...s, loading: false, error: r.error }));
      setInboxTick((t) => t + 1);
      return;
    }
    setState((s) => {
      const nextData = Array.isArray(s.data) ? [...s.data] : [undefined, undefined, undefined];
      targetIndices.forEach((slotIdx, k) => {
        nextData[slotIdx] = r.data[k];
      });
      return { loading: false, data: nextData };
    });
    setInboxTick((t) => t + 1);
  }, []);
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
      const k = e.key.toLowerCase();
      if (k === "b") {
        if (e.target?.closest?.("input, textarea, select, [contenteditable='true']")) return;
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
    readInbox((...args) => footnoteRecent(SUMMARY_FRESH_MS, ...args), reads).then(({ values }) => {
      // A failed read keeps the last good value; the badge stays blank until `memory-review` has answered (#569).
      if (live) setInboxSummary((prev) => ({ ...prev, ...values }));
    });
    return () => {
      live = false;
    };
  }, [inboxTick]);

  const inboxCounts =
    inboxSummary?.review != null ? countInboxPending({ ...inboxSummary, projects, status }) : null;
  const meta = SCREENS[screen];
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
              {collapsed ? <PanelLeftOpen size={15} strokeWidth={1.75} /> : <PanelLeftClose size={15} strokeWidth={1.75} />}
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
              <Command size={15} strokeWidth={1.75} />
            </button>
          </Tip>
          <Tip tip="Mini window" side="bottom">
            <button type="button" className="ic-btn top-ctl" onClick={() => switchTo("mini")} aria-label="Switch to the mini window">
              <Minimize2 size={15} strokeWidth={1.75} />
            </button>
          </Tip>
          <Tip tip={state.loading ? "Reading…" : "Refresh"} side="bottom">
            <button type="button" className="ic-btn top-ctl" onClick={() => refresh()} disabled={state.loading} aria-label="Refresh data">
              <RefreshCw size={15} strokeWidth={1.75} className={state.loading ? "spin" : ""} />
            </button>
          </Tip>
          <WindowControls maximized={maximized} />
        </div>
      </header>
      <div className="shell">
        <Sidebar status={status} projects={projects} inboxCounts={inboxCounts} screen={screen} go={go} collapsed={collapsed} />
        <main className="viewport">
          <Scroll label={meta.title} key={screen}>
          <Suspense fallback={<div className="body"><span className="skel big" /><span className="skel" /></div>}>
          {screen === "enterprise" ? (
            <Enterprise />
          ) : state.error ? (
            <Problem error={state.error} retry={() => refresh()} />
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
            <Skills onChange={() => refresh(["status"])} />
          ) : screen === "code" ? (
            <Code projects={projects} view={["symbol", "layers"].includes(view) ? view : "map"} go={(v) => go(`code/${v}`)} />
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
function Options({ version }) {
  const [palette, choose] = usePalette();
  const [hotkey, setHotkey] = useState({ enabled: false, registered: false, supported: true, shortcut: "Ctrl+Shift+Space", locked: false, reason: null, error: null, unknown: false });
  const [hkBusy, setHkBusy] = useState(false);
  const [autoUpd, setAutoUpd] = useState({ value: true, locked: false, reason: null, error: null });
  const [autoBusy, setAutoBusy] = useState(false);
  const menu = useRef(null);
  const loadHotkey = useCallback(() => {
    getQuickPaletteHotkey().then((s) => s && setHotkey((prev) => ({ ...prev, ...s })), () => {});
  }, []);
  const loadAutoUpd = useCallback(() => {
    footnote("config", "get", UPDATE_CHECK_KEY).then((o) => setAutoUpd((prev) => ({ ...prev, value: autoCheckOn(o), locked: Boolean(o?.locked), reason: o?.reason ?? null })), () => {});
  }, []);
  useEffect(() => { loadHotkey(); loadAutoUpd(); }, [loadHotkey, loadAutoUpd]);
  const onToggle = (e) => {
    if (e.newState === "open") {
      loadHotkey();
      loadAutoUpd();
      requestAnimationFrame(() => menu.current?.querySelector("[aria-checked='true']")?.focus());
    }
  };
  const flipHotkey = async (next) => {
    setHkBusy(true);
    try {
      const updated = await setQuickPaletteHotkey(next);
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
      await footnote("config", "set", UPDATE_CHECK_KEY, next ? "true" : "false");
      setAutoUpd((prev) => ({ ...prev, value: next, error: null }));
      announceUpdateCheck(next);
      toast(updateCheckToast(next));
    } catch (e) {
      setAutoUpd((prev) => ({ ...prev, error: String(e) }));
    } finally {
      setAutoBusy(false);
    }
  };
  const onKey = (e) => {
    if (e.key !== "ArrowLeft" && e.key !== "ArrowRight") return;
    const list = [...(menu.current?.querySelectorAll("[role='radio']") ?? [])];
    const at = list.indexOf(document.activeElement);
    if (at < 0) return;
    e.preventDefault();
    list[(at + (e.key === "ArrowRight" ? 1 : list.length - 1)) % list.length]?.focus();
  };
  return (
    <>
      <Tip tip="Options" side="right">
        <button type="button" className="ic-btn anchor-self" popoverTarget="options" aria-label="Options" aria-haspopup="dialog"
          style={{ "--anchor": "--options" }}>
          <Settings2 size={15} strokeWidth={1.75} />
        </button>
      </Tip>
      <div ref={menu} id="options" popover="auto" role="dialog" aria-label="Options" className="menu options lglass"
        style={{ "--anchor": "--options" }} onToggle={onToggle} onKeyDown={onKey}>
        <div className="menu-title">Palette · {PALETTES.find((p) => p.id === palette)?.name}</div>
        <div className="swatches" role="radiogroup" aria-label="Palette">
          {PALETTES.map((p) => (
            <button key={p.id} type="button" role="radio" aria-checked={palette === p.id} aria-label={p.name} className="swatch"
              onClick={() => choose(p.id)} style={{ background: `linear-gradient(135deg, ${p.sw[0]} 50%, ${p.sw[1]} 50%)` }}>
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
                disabled={hkBusy || !hotkey.supported || hotkey.unknown}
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
              <Switch checked={autoUpd.value} label="Check for updates automatically" disabled={autoBusy} onChange={flipAutoUpd} />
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
function Updater({ version }) {
  const [u, setU] = useState({ state: "idle" }); // idle | checking | current | available | downloading | ready | installing | error
  const check = useCallback(() => {
    setU((x) => (x.state === "downloading" || x.state === "ready" || x.state === "installing" ? x : { ...x, state: "checking" }));
    footnote("update", "--check").then(
      (r) => setU((x) => (x.state === "downloading" || x.state === "ready" || x.state === "installing" ? x
        : { ...r, state: r.newer ? "available" : "current" })),
      (e) => setU((x) => ({ ...x, state: "error", error: String(e), retry: "check" })),
    );
  }, []);
  const [auto, setAuto] = useState(null); // null until `launcher.update_check` is read
  useEffect(() => {
    let live = true;
    footnote("config", "get", UPDATE_CHECK_KEY).then((o) => live && setAuto(autoCheckOn(o)), () => live && setAuto(true));
    const onChange = (e) => setAuto(Boolean(e.detail?.value));
    window.addEventListener(UPDATE_CHECK_EVENT, onChange);
    return () => { live = false; window.removeEventListener(UPDATE_CHECK_EVENT, onChange); };
  }, []);
  useEffect(() => {
    if (!auto) return undefined;
    const first = setTimeout(check, 4000);
    const every = setInterval(check, SIX_HOURS);
    return () => { clearTimeout(first); clearInterval(every); };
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
    );
    return () => {
      active = false;
      stop();
    };
  }, [u.state]);
  const download = () => {
    setU((x) => ({ ...x, state: "downloading", pct: 0 }));
    footnote("update", "--download").then(
      (r) => setU((x) => (r.up_to_date ? { ...x, state: "current" } : { ...x, state: "ready", pct: 100 })),
      (e) => setU((x) => ({ ...x, state: "error", error: String(e), retry: "download" })),
    );
  };
  const restart = () => {
    setU((x) => ({ ...x, state: "installing" }));
    installUpdate().then(
      (r) => r?.up_to_date && setU((x) => ({ ...x, state: "current" })),
      (e) => setU((x) => ({ ...x, state: "error", error: String(e), retry: "download" })),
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
        <view.Icon size={15} strokeWidth={1.9} className={view.spin ? "spin" : ""} />
        {view.ring && (
          <svg className="upd-ring" viewBox="0 0 30 30" aria-hidden="true">
            <rect x="1.5" y="1.5" width="27" height="27" rx="9" pathLength="100" className="track" />
            <rect x="1.5" y="1.5" width="27" height="27" rx="9" pathLength="100" className="fill"
              style={{ strokeDashoffset: 100 - (u.pct ?? 0) }} />
          </svg>
        )}
        {view.badge === "new" && <span className="badge-dot" aria-hidden="true" />}
        {view.badge === "ok" && u.state === "ready" && <span className="badge-ok" aria-hidden="true"><Check size={8} strokeWidth={4} /></span>}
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
        <Minus size={14} strokeWidth={1.75} />
      </button>
      <button type="button" className="win-btn" onClick={toggleMax} aria-label={maximized ? "Restore" : "Maximize"} title={maximized ? "Restore" : "Maximize"}>
        {maximized ? <Copy size={12} strokeWidth={1.75} /> : <Square size={12} strokeWidth={1.75} />}
      </button>
      <button type="button" className="win-btn close" onClick={close} aria-label="Hide to tray" title="Hide to tray">
        <X size={14} strokeWidth={1.75} />
      </button>
    </div>
  );
}

/** Top-left Footnote button: opens a single-item popover proposing only the installed Version. */
function BrandMenu({ version }) {
  const pop = useRef(null);
  const copyVersion = () => {
    if (version) {
      try {
        navigator.clipboard?.writeText(version).catch(() => {});
      } catch {
        /* ignore: clipboard unavailable */
      }
      toast(`Footnote ${version}`);
    }
    pop.current?.hidePopover?.();
  };
  return (
    <>
      <button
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
      >
        <button type="button" role="menuitem" className="menu-item brand-ver-item" onClick={copyVersion}>
          <span className="menu-lbl">Version</span>
          <span className="menu-hint">{version ?? "–"}</span>
        </button>
      </div>
    </>
  );
}

const RAIL_KPI_ICON = {
  memories: Brain,
  recalls: ActivityIcon,
  graphs: GitFork,
  dirty: GitCommitHorizontal,
};

function RailKpiBubble({ status, projects }) {
  const kpis = buildRailKpis(status, projects);
  const [kpiId, setKpiId] = useState(() => {
    try {
      return localStorage.getItem(RAIL_KPI_KEY) || "memories";
    } catch {
      return "memories";
    }
  });
  const kpi = kpis.find((x) => x.id === kpiId) ?? kpis[0];
  const Icon = RAIL_KPI_ICON[kpi.id] ?? Brain;
  const cycle = () => {
    const next = nextRailKpiId(kpis, kpi.id);
    setKpiId(next);
    try {
      localStorage.setItem(RAIL_KPI_KEY, next);
    } catch {
      /* ignore: localStorage unavailable */
    }
  };
  return (
    <div className="rail-kpi-wrap">
      <Tip tip={`${kpi.detail} · Click to switch`} side="right">
        <button
          type="button"
          className={`rail-kpi stat${kpi.tone === "bad" ? " bad" : " on"} tone-${kpi.tone}`}
          onClick={cycle}
          aria-label={`${kpi.detail}. Click to switch KPI`}
        >
          <span className="stat-ic" aria-hidden="true">
            <Icon size={13} strokeWidth={1.9} />
          </span>
          <b className="rail-kpi-val">{kpi.value}</b>
        </button>
      </Tip>
    </div>
  );
}

function Sidebar({ status, projects, inboxCounts, screen, go, collapsed }) {
  const memory = status?.products?.memory;
  const library = status?.products?.library;
  const code = status?.products?.code;
  const models = status?.models?.models ?? [];
  const onDisk = models.reduce((sum, m) => sum + (m.installed ? m.bytes ?? 0 : 0), 0);
  const badge = (text, product) => (
    <span className="n">
      {text}
      {product !== undefined && <span className={live(product) ? "dot" : "dot off"} />}
    </span>
  );
  const item = (name, Icon, label, extra, tipText, hasPip = false) => {
    const btn = (
      <button
        key={name}
        type="button"
        className="item"
        aria-current={screen === name ? "page" : undefined}
        aria-label={collapsed ? (typeof label === "string" ? label : tipText) : undefined}
        onClick={() => go(name)}
      >
        <Icon size={collapsed ? 16 : 15} strokeWidth={1.75} className="nav-ic" aria-hidden="true" />
        {collapsed ? (
          <>
            <span className="sr-only">{typeof label === "string" ? label : tipText}</span>
            {hasPip && <span className="inbox-rail-pip" aria-hidden="true" />}
          </>
        ) : (
          <>
            <span className="nav-lbl">{label}</span>
            {extra}
          </>
        )}
      </button>
    );
    return collapsed ? <Tip key={name} tip={tipText || label} side="right">{btn}</Tip> : btn;
  };

  const renderItem = (entry) => {
    switch (entry.id) {
      case "overview":
        return item("overview", LayoutDashboard, entry.label);
      case "search":
        return item("search", SearchIcon, entry.label, <span className="n kbd">Ctrl K</span>, "Search (Ctrl+K)");
      case "code":
        return item(
          "code",
          GitFork,
          entry.label,
          badge(graphs(code?.graphs), code),
          code?.graphs !== undefined ? `Code · ${graphs(code.graphs)}` : "Code",
        );
      case "library":
        return item(
          "library",
          BookOpen,
          entry.label,
          badge(library?.corpora ? num(library.corpora.length) : "", library),
          library?.corpora ? `Library · ${num(library.corpora.length)}` : "Library",
        );
      case "inbox": {
        const total = inboxCounts?.total ?? 0;
        const tip = inboxCounts ? `Review Inbox · ${num(total)} pending` : "Review Inbox";
        const extra = (
          <span className={`n${total > 0 ? " inbox-cnt" : ""}`}>
            {inboxCounts ? num(total) : ""}
            <span className={total > 0 ? "dot inbox-dot warn" : "dot inbox-dot"} aria-hidden="true" />
          </span>
        );
        return item("inbox", Inbox, entry.label, extra, tip, total > 0);
      }
      case "memory":
        return item(
          "memory",
          Brain,
          entry.label,
          badge(memory ? num(memory.memories) : "", memory),
          memory ? `Memory · ${num(memory.memories)}` : "Memory",
        );
      case "skills":
        return item("skills", Sparkles, entry.label);
      case "usage":
        return item("usage", BarChart3, entry.label);
      case "activity":
        return item("activity", ActivityIcon, entry.label);
      case "models":
        return item(
          "models",
          Cpu,
          entry.label,
          <span className="n">{status ? `${models.filter((m) => m.installed).length} / ${models.length}` : ""}</span>,
          status ? `Models · ${models.filter((m) => m.installed).length} / ${models.length}` : "Models",
        );
      case "plugins":
        return item("plugins", Plug, entry.label);
      case "projects":
        return item(
          "projects",
          FolderGit2,
          entry.label,
          <span className="n">{projects ? num(projects.projects.length) : ""}</span>,
          projects ? `Projects · ${num(projects.projects.length)}` : "Projects",
        );
      default:
        return null;
    }
  };

  const setupMain = SETUP_ITEMS.filter((s) => s.id !== "enterprise");
  const enterpriseItem = SETUP_ITEMS.find((s) => s.id === "enterprise");

  return (
    <aside className={`side${collapsed ? " collapsed" : ""}`}>
      <div className="side-scroll">
        {NAV_GROUPS.map((group) => (
          <div key={group.id}>
            <h2 className="grp" aria-hidden={collapsed || undefined}>{group.label}</h2>
            <nav className="nav" aria-label={group.label}>
              {group.items.map(renderItem)}
            </nav>
          </div>
        ))}
        {collapsed && <RailKpiBubble status={status} projects={projects} />}
      </div>
      <div className="side-setup">
        <h2 className="grp" aria-hidden={collapsed || undefined}>Setup</h2>
        <nav className="nav" aria-label="Setup">
          {setupMain.map(renderItem)}
        </nav>
        {/* Last before the footer and etched into the rail: an invitation to look, not a sales banner. */}
        {enterpriseItem && (
          <nav className="nav ent-cta" aria-label={enterpriseItem.label}>
            {collapsed
              ? item("enterprise", Building2, enterpriseItem.label, null, `${enterpriseItem.label} · ${enterpriseItem.subtitle}`)
              : item(
                  "enterprise",
                  Building2,
                  <span className="ent-t"><b>{enterpriseItem.label}</b><small>{enterpriseItem.subtitle}</small></span>,
                  <span className="n" aria-hidden="true">›</span>,
                )}
          </nav>
        )}
      </div>
      <div className="foot">
        <Options version={status?.version} />
        {!collapsed && (
          <span className="foot-txt">
            <span>Free and open source</span>
            {onDisk > 0 && <span className="mono">{mb(onDisk)} of models</span>}
          </span>
        )}
        <Updater version={status?.version} />
      </div>
    </aside>
  );
}

/** Once after Footnote reopens on another version: agents keep their running MCP server (the old binary, set aside by the
 * installer) until they restart, so the note names the connected agents to restart. Remembered in this window's storage. */
function useUpdatedNote(status) {
  const version = status?.version;
  useEffect(() => {
    if (!version) return;
    let seen = null;
    try {
      seen = localStorage.getItem("footnote.version.seen");
      localStorage.setItem("footnote.version.seen", version);
    } catch {
      return; // no storage: no way to tell a new version from a first start
    }
    if (!seen || seen === version) return;
    const agents = (status.products?.memory?.agents ?? []).filter((a) => a.mcp_server).map((a) => AGENTS[a.agent] ?? a.agent);
    toast(
      `Updated to ${version}. Restart ${agents.length ? agents.join(", ") : "your agents"} to load the new MCP server; hooks use it already.`,
      "ok",
      { sticky: true },
    );
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [version]);
}

/** A product is live when it is in this build and switched on (the dot beside its name). */
const live = (p) => p !== undefined && p.built !== false && p.enabled !== false;

const graphs = (n) => (n === undefined ? "" : n === 1 ? "1 graph" : `${num(n)} graphs`);

function Overview({ status, projects, activity, refresh, go }) {
  const p = status?.products;
  const memory = p?.memory;
  const code = p?.code;
  const sw = (key, title) => ({ product: key, title, built: p?.[key]?.built, enabled: p?.[key]?.enabled !== false, refresh });
  const recent = (projects?.projects ?? []).filter((x) => x.exists).slice(0, 6);
  return (
    <div className="body overview-grid">
      <div className="overview-main">
        <div className="row">
          <Card {...sw("memory", "Memory")} big={memory && (memory.built === false ? "–" : num(memory.memories))}
            sub={memory && (memory.built === false ? "" : `${num(memory.saved_last_7_days)} saved · ${num(memory.recalls_last_7_days)} recalls in 7 days`)} />
          <Card {...sw("library", "Library")} big={p && (p.library?.built ? (p.library.enabled === false ? "Off" : "On") : "–")}
            sub={p && (p.library?.built ? "Your folders and docs, searched by any agent" : "")} />
          <Card {...sw("code", "Code")} big={code && (code.built ? num(code.graphs) : "–")}
            sub={code && (!code.built ? "" : `project ${code.graphs === 1 ? "graph" : "graphs"}${code.rust_indexer ? " · rust-analyzer found" : ""}`)} />
        </div>
        <div className="bar">
          <h2 className="section">Projects agents worked in</h2>
          {projects?.projects?.length > recent.length && (
            <button type="button" className="help-link" style={{ marginLeft: "auto" }} onClick={() => go("projects")}>
              All {num(projects.projects.length)} projects
            </button>
          )}
        </div>
        {!projects ? <span className="skel" /> : recent.length === 0 ? (
          <p className="empty">No project yet. A project appears here when an agent starts a session in it.</p>
        ) : (
          <div className="mini-projects">
            <Suspense fallback={<span className="skel" />}>
              {recent.map((x) => <ProjectCard key={x.path} p={x} refresh={refresh} />)}
            </Suspense>
          </div>
        )}
        <h2 className="section">Agents</h2>
        <Agents list={memory?.agents} loading={!status} refresh={refresh} />
      </div>
      <Activity activity={activity} />
    </div>
  );
}

/** A product card. Its switch is the product's on/off setting (`footnote config set <product>.enabled`): off, agents lose its
 * tools at once and Memory's hook goes quiet; nothing is deleted. A company policy can refuse the change; its reason is shown. */
function Card({ product, title, built, enabled, refresh, big, sub }) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState(null);
  const known = built !== undefined;
  const flip = async () => {
    setBusy(true);
    setError(null);
    try {
      await footnote("config", "set", `${product}.enabled`, String(!enabled));
      await refresh(["status"]);
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };
  return (
    <section className={`card sq lit${known && (!built || !enabled) ? " muted" : ""}`}>
      <h2>
        <span className={known && built && enabled ? "dot" : "dot off"} />
        {title}
        {known && (built ? (
          <Switch checked={enabled} label={`${title} on`} onChange={flip} disabled={busy} />
        ) : (
          <span className="state">Not in this build</span>
        ))}
      </h2>
      {big === undefined ? <span className="skel big" /> : <div className="big">{big}</div>}
      {sub === undefined ? <span className="skel" /> : (
        <div className="sub">{known && built && !enabled ? "Off: agents get none of its tools. Nothing is deleted." : sub}</div>
      )}
      {error && <div className="sub warn" role="alert">{error}</div>}
    </section>
  );
}

/** Each agent as a glass chip: green when Memory's hooks and MCP server are both connected, amber when one is missing,
 * red when both are. The repair button reconnects the selected agent. */
function Agents({ list, loading, refresh }) {
  const [busy, setBusy] = useState(false);
  if (loading) return <span className="skel" />;
  if (!list?.length)
    return (
      <p className="empty">
        No agent connected. Run <code>footnote install --memory</code> to connect Claude Code, Codex and others.
      </p>
    );
  const repair = async (agent, name) => {
    setBusy(true);
    try {
      await footnote("install", "--memory", "--agent", agent);
      toast(`Reconnected ${name}. Restart it to load the hooks.`);
      await refresh?.(["status"]);
    } catch (e) {
      toast(String(e), "warn");
    } finally {
      setBusy(false);
    }
  };
  const pict = (on, Icon, what) => (
    <Tip tip={`${what}: ${on ? "connected" : "missing"}`}>
      <span className={`stat idle${on ? " on" : " miss"}`} role="img" aria-label={`${what} ${on ? "connected" : "missing"}`} tabIndex={0}>
        <span className="stat-ic"><Icon size={13} strokeWidth={1.9} /></span>
      </span>
    </Tip>
  );
  return (
    <div className="agents">
      {list.map((a) => {
        const name = AGENTS[a.agent] ?? a.agent;
        const missing = [!a.hooks && "hooks", !a.mcp_server && "MCP server"].filter(Boolean);
        const health = missing.length === 0 ? (a.hooks_untrusted ? "part" : "ok") : missing.length === 1 ? "part" : "off";
        return (
          <div key={a.agent} className={`agent surface sq lit ${health}`}>
            <b>{name}</b>
            {a.hooks && a.hooks_untrusted ? (
              <Tip tip={`${name} has not trusted Footnote's hooks yet, so it skips them: no memories and no lean commands. Click to open ${name}: it lists the hooks that need review at start; trust Footnote's.`}>
                <button type="button" className="stat idle warn" onClick={() => openCodex().catch((e) => toast(String(e), "warn"))}
                  aria-label={`Memory hooks not trusted by ${name}. Open ${name} to review and trust them`}>
                  <span className="stat-ic"><Webhook size={13} strokeWidth={1.9} /></span>
                </button>
              </Tip>
            ) : pict(a.hooks, Webhook, "Memory hooks")}
            {pict(a.mcp_server, Plug, "MCP server")}
            {missing.length > 0 && (
              <Tip tip={busy ? "Reconnecting…" : `Reconnect: install the missing ${missing.join(" and ")} for ${name}`}>
                <button type="button" className="ic-btn fix" disabled={busy} onClick={() => repair(a.agent, name)}
                  aria-label={`Reconnect ${name}: install the missing ${missing.join(" and ")}`}>
                  {busy ? <RefreshCw size={14} strokeWidth={1.9} className="spin" /> : <Wrench size={14} strokeWidth={1.9} />}
                </button>
              </Tip>
            )}
          </div>
        );
      })}
    </div>
  );
}

function Activity({ activity }) {
  const [tip, setTip] = useState(null); // { kind: "info" } | { kind: "cell", d: number, h: number } | null
  const colRef = useRef(null);
  const tipRef = useRef(null);
  const tipId = useId();
  const grid = activity ? buildActivityGrid(activity) : null;

  useLayoutEffect(() => {
    const col = colRef.current;
    const el = tipRef.current;
    if (!col || !el || !tip) return;
    const target =
      tip.kind === "info"
        ? col.querySelector(".act-info")
        : col.querySelector(`circle.h[data-d="${tip.d}"][data-h="${tip.h}"]`);
    if (!target) return;
    const box = col.getBoundingClientRect();
    const t = target.getBoundingClientRect();
    let left = t.left - box.left + t.width / 2 - el.offsetWidth / 2;
    left = Math.max(0, Math.min(left, box.width - el.offsetWidth));
    el.style.setProperty("--tx", `${Math.round(left)}px`);
    el.style.setProperty("--ty", `${Math.round(t.bottom - box.top + 8)}px`);
  }, [tip, activity]);

  const onCellKey = (e, d, h) => {
    let next = null;
    if (e.key === "ArrowRight") next = [d, (h + 1) % 24];
    else if (e.key === "ArrowLeft") next = [d, (h + 23) % 24];
    else if (e.key === "ArrowDown") next = [(d + 1) % 7, h];
    else if (e.key === "ArrowUp") next = [(d + 6) % 7, h];
    else if (e.key === "Escape") {
      e.preventDefault();
      setTip(null);
      return;
    }
    if (next) {
      e.preventDefault();
      colRef.current?.querySelector(`circle.h[data-d="${next[0]}"][data-h="${next[1]}"]`)?.focus();
    }
  };

  const activeRow = tip?.kind === "cell" ? grid?.rows[tip.d] : null;
  const activeDot = activeRow ? activeRow.dots[tip.h] : null;
  const unhourlyDay = activeRow && activeRow.saved > 0 && activeRow.hourlySaved === 0;

  return (
    <aside className="feed card lit" aria-label="Activity">
      {!grid ? (
        <>
          <h2 className="section">Activity</h2>
          <span className="skel" />
        </>
      ) : (
        <div
          ref={colRef}
          className="act-col"
          onPointerLeave={() => setTip(null)}
        >
          <div className="act-top">
            <span className="act-cap">
              Activity <em>this week</em>
              <button
                type="button"
                className="act-info"
                aria-label="How to read this"
                aria-describedby={tip?.kind === "info" ? tipId : undefined}
                onPointerEnter={() => setTip({ kind: "info" })}
                onFocus={() => setTip({ kind: "info" })}
                onBlur={() => setTip(null)}
                onKeyDown={(e) => e.key === "Escape" && setTip(null)}
              >
                i
              </button>
            </span>
            <span className="act-legend">
              <span><i style={{ background: "var(--save)" }} />Saved</span>
              <span><i style={{ background: "var(--recall)" }} />Recalls</span>
            </span>
          </div>
          <div className="act-ticks" aria-hidden="true">
            {[0, 6, 12, 18].map((h) => (
              <span key={h} style={{ left: `${(h + 0.5) * SLOT}px` }}>{hh(h)}</span>
            ))}
          </div>
          <div className={`act-grid${tip?.kind === "cell" ? " focus" : ""}`}>
            {grid.rows.map((row, di) => (
              <FragmentRow
                key={row.date}
                row={row}
                di={di}
                tip={tip}
                tipId={tipId}
                setTip={setTip}
                onCellKey={onCellKey}
              />
            ))}
          </div>
          <div className="act-foot">
            <span><b>{num(grid.totals.saved)}</b> saved</span>
            <span><b>{num(grid.totals.recalls)}</b> recalls</span>
            <span><b>{num(grid.totals.sessions)}</b> sessions</span>
          </div>
          <div
            ref={tipRef}
            id={tipId}
            role="tooltip"
            className={`act-tip${tip?.kind === "info" ? " prose" : ""}${tip ? " on" : ""}`}
          >
            {tip?.kind === "info" ? (
              "One dot per hour. Bigger means more happened; the colour follows the legend, blended when both."
            ) : activeRow && activeDot ? (
              <>
                {activeRow.wd} {activeRow.short} · {hh(activeDot.h)}:00
                {activeDot.busiest && <span className="k"> · busiest</span>}
                <br />
                <span className="s">
                  {unhourlyDay ? `${num(activeRow.saved)} saved that day` : `${num(activeDot.saved)} saved`}
                </span>
                {" · "}
                <span className="r">{num(activeDot.recalls)} recalls</span>
              </>
            ) : null}
          </div>
        </div>
      )}
      {activity?.most_used?.length > 0 && (
        <>
          <h2 className="section" style={{ marginTop: 8 }}>Most recalled</h2>
          {activity.most_used.slice(0, 6).map((m) => (
            <div className="ev" key={m.id}>
              <span className="mono id">#{m.id}</span>
              <div title={m.memory?.text ?? ""}>
                {m.memory ? <span className="clamp">{m.memory.text}</span> : <span className="dimmed">no longer in memory</span>}
                <span className="dimmed">{num(m.times)} times{m.memory?.scope ? ` · ${m.memory.scope}` : ""}</span>
              </div>
            </div>
          ))}
        </>
      )}
    </aside>
  );
}

function FragmentRow({ row, di, tip, tipId, setTip, onCellKey }) {
  return (
    <>
      <div className={`act-day${row.today ? " today" : ""}`}>{row.wd}</div>
      <svg
        width={GRID_W}
        height={ROW_H}
        role="group"
        aria-label={`${row.wd} ${row.short}: ${num(row.saved)} saved, ${num(row.recalls)} recalls`}
      >
        {row.dots.map((dot) => {
          const lit = tip?.kind === "cell" && (tip.d === di || tip.h === dot.h);
          const focused = tip?.kind === "cell" && tip.d === di && tip.h === dot.h;
          return (
            <g key={dot.h}>
              <circle
                className={`h${lit ? " on" : ""}`}
                data-d={di}
                data-h={dot.h}
                tabIndex={0}
                role="button"
                aria-label={`${row.wd} ${row.short} ${hh(dot.h)}:00: ${num(dot.saved)} saved, ${num(dot.recalls)} recalls${dot.busiest ? ", busiest hour" : ""}`}
                aria-describedby={focused ? tipId : undefined}
                cx={dot.cx}
                cy={dot.cy}
                r={dot.r}
                fill={dot.fill}
                onPointerEnter={() => setTip({ kind: "cell", d: di, h: dot.h })}
                onFocus={() => setTip({ kind: "cell", d: di, h: dot.h })}
                onBlur={() => setTip(null)}
                onKeyDown={(e) => onCellKey(e, di, dot.h)}
              />
              {dot.busiest && <circle className="act-ring" cx={dot.cx} cy={dot.cy} r={dot.ringR} />}
            </g>
          );
        })}
      </svg>
    </>
  );
}

function Problem({ error, retry }) {
  const missing = error === "ENGINE_MISSING";
  return (
    <div className="body">
      <div className="msg" role="alert">
        <h2>{missing ? "The Footnote engine was not found" : "Footnote could not read its data"}</h2>
        {missing ? (
          <p>
            Install <code>footnote</code>, or set <code>FOOTNOTE_BIN</code> to its path, then try again.
          </p>
        ) : (
          <p className="mono">{error}</p>
        )}
        <div className="actions">
          {missing && (
            <button className="btn primary" onClick={() => openSupport("install")}>Get Footnote</button>
          )}
          <button className="btn" onClick={retry}>Try again</button>
        </div>
      </div>
    </div>
  );
}
