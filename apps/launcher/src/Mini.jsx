import "./mini.css";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Bot, Brain, ChevronLeft, ChevronRight, Coins, GitCommitHorizontal, Library as LibraryIcon, Maximize2, X } from "lucide-react";
import { AGENTS, SUMMARY_FRESH_MS, footnote, footnoteCurrent, inApp, num, pollVisible, reportReady, switchTo } from "./data.js";
import { sumTokens, tokens, usd } from "./format.js";

export { switchTo };

// Mini window (DESIGN.md section 11, reworked 22 Nov 2026): the tray's quick look. One squircle widget, no OS frame; a
// slider of single-KPI cards (Memory, today's usage, work to commit, agents, Library and Code), docked to the taskbar
// work area as a non-movable info bubble with open-full and close controls. Anything to act on opens the full window.

const KEY = "footnote.mini.slide";
const SLIDE_IDS = ["memory", "usage", "commit", "agents", "library"];
const readSlide = () => {
  try { return Number(localStorage.getItem(KEY)) || 0; } catch { return 0; }
};

function useEngine(args, every, run = footnote, poll = pollVisible, enabled = true) {
  const [v, setV] = useState({});
  const key = args.join(" ");
  useEffect(() => {
    if (!enabled) return;
    let live = true;
    const stop = poll(
      () => run(...args).then((data) => live && setV({ data }), (error) => live && setV({ error: String(error) })),
      every,
      { immediate: true, nativeVisible: true },
    );
    return () => {
      live = false;
      stop();
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [key, every, run, poll, enabled]);
  return v;
}

export default function Mini({
  run = footnote,
  recent = run === footnote ? footnoteCurrent : null,
  poll = pollVisible,
} = {}) {
  useEffect(() => {
    if (!inApp) return;
    const id = requestAnimationFrame(() => { reportReady().catch(() => {}); });
    return () => cancelAnimationFrame(id);
  }, []);
  const track = useRef(null);
  const [at, setAt] = useState(readSlide);
  const activeSlide = SLIDE_IDS[((at % SLIDE_IDS.length) + SLIDE_IDS.length) % SLIDE_IDS.length];
  // The status poll is as long as the cache's stale window: bound the age, or each tick shows the one before.
  const runStatus = useMemo(() => (recent ? (...args) => recent(SUMMARY_FRESH_MS, ...args) : run), [recent, run]);
  const status = useEngine(["status", "--memory"], 30_000, runStatus, poll, true);
  const p = status.data?.products;
  const statusSettled = Boolean(status.data || status.error);
  const usage = useEngine(["usage", "--days", "1"], 60_000, run, poll, activeSlide === "usage");
  const projects = useEngine(
    ["projects"],
    60_000,
    run,
    poll,
    activeSlide === "commit" || (activeSlide === "library" && statusSettled && p?.code?.graphs == null),
  );
  const options = useEngine(
    ["options"],
    60_000,
    run,
    poll,
    activeSlide === "library" && statusSettled && !p?.library,
  );
  const memory = p?.memory;
  const agents = memory?.agents ?? [];
  const broken = agents.filter((a) => !a.hooks || !a.mcp_server);
  const dirty = (projects.data?.projects ?? []).filter((x) => x.git?.uncommitted > 0);
  const t = usage.data?.totals;
  const libOpt = options.data?.options?.find((o) => o.key === "library.enabled");
  const libOn = p?.library ? (p.library.built && p.library.enabled !== false) : (libOpt ? libOpt.value !== false : null);
  const libEnabled = p?.library ? p.library.enabled !== false : (libOpt ? libOpt.value !== false : null);
  const codeGraphs = p?.code?.graphs ?? (projects.data?.projects ? projects.data.projects.filter((x) => x.code_graph).length : null);

  const statusGap = status.error ? "Status could not be read" : status.data ? "Not reported" : "Reading status…";
  const graphs = codeGraphs != null ? num(codeGraphs) : "–";
  const graphsText = codeGraphs != null ? `${graphs} code graphs`
    : projects.error ? "code graphs unavailable" : "reading code graphs…";
  const libraryGap = options.error || status.error ? "Library state could not be read" : "Reading Library state…";

  const slides = [
    { id: "memory", Icon: Brain, label: "Memory", go: "memory", open: "Memory",
      big: memory ? num(memory.memories) : "–",
      sub: memory ? `${num(memory.saved_last_7_days)} saved · ${num(memory.recalls_last_7_days)} recalls this week` : statusGap },
    { id: "usage", Icon: Coins, label: "Today", go: "usage", open: "Usage",
      big: t ? tokens(sumTokens(t)) : "–",
      sub: t ? `${usd.format(t.api_price_usd ?? 0)} at list prices · ${num(t.requests)} requests` : "" },
    { id: "commit", Icon: GitCommitHorizontal, label: "To commit", go: "projects", open: "Projects", tone: projects.data ? (dirty.length ? "bad" : "ok") : projects.error ? "warn" : null,
      big: projects.data ? (dirty.length ? num(dirty.length) : "None") : "–",
      sub: !projects.data ? (projects.error ? "Projects could not be read" : "Reading projects…")
        : dirty.length ? dirty.slice(0, 3).map((x) => `${x.name} ${x.git.uncommitted}`).join(" · ") : "Every project is committed" },
    { id: "agents", Icon: Bot, label: "Agents", go: "overview", open: "Overview", tone: broken.length || status.error ? "warn" : agents.length ? "ok" : null,
      big: agents.length ? `${agents.length - broken.length}/${agents.length}` : "–",
      sub: broken.length ? `Needs repair: ${broken.map((a) => AGENTS[a.agent] ?? a.agent).join(", ")}`
        : agents.length ? "Hooks and MCP connected" : memory ? "No agents found" : statusGap },
    { id: "library", Icon: LibraryIcon, label: "Library · Code", go: "library", open: "Library",
      big: libOn !== null ? `${libOn ? "On" : "Off"} · ${graphs}` : "–",
      sub: libEnabled !== null ? `Docs search ${libEnabled ? "on" : "off"} · ${graphsText}` : libraryGap },
  ];
  const n = slides.length;

  const to = useCallback((i, smooth = true) => {
    const k = ((i % n) + n) % n;
    setAt(k);
    try { localStorage.setItem(KEY, String(k)); } catch { /* ignore: slide persistence is a convenience */ }
    const reduceMotion = typeof matchMedia === "function" && matchMedia("(prefers-reduced-motion: reduce)").matches;
    track.current?.scrollTo({ left: k * track.current.clientWidth, behavior: smooth && !reduceMotion ? "smooth" : "instant" });
  }, [n]);
  useEffect(() => { to(at, false); }, []); // eslint-disable-line react-hooks/exhaustive-deps
  const onScroll = (e) => {
    const w = e.currentTarget.clientWidth;
    if (!w) return;
    const k = Math.round(e.currentTarget.scrollLeft / w);
    if (k !== at) {
      setAt(k);
      try { localStorage.setItem(KEY, String(k)); } catch { /* ignore: slide persistence is a convenience */ }
    }
  };
  const win = useCallback(async (what) => {
    if (!inApp) return what === "full" && switchTo("main");
    const w = getCurrentWindow();
    if (what === "close") w.close();
    else switchTo("main", null);
  }, []);

  useEffect(() => {
    const onKey = (e) => {
      if (e.defaultPrevented || e.altKey || e.ctrlKey || e.metaKey) return;
      if (e.key === "ArrowRight") {
        e.preventDefault();
        to(at + 1);
      } else if (e.key === "ArrowLeft") {
        e.preventDefault();
        to(at - 1);
      } else if (e.key === "Escape") {
        e.preventDefault();
        win("close");
      }
    };
    addEventListener("keydown", onKey);
    return () => removeEventListener("keydown", onKey);
  }, [at, to, win]);

  return (
    <div className="mw">
      <header className="mw-top">
        <span className="lens" aria-hidden="true">1</span>
        <span className="mw-title">Footnote</span>
        {status.error && <span className="warn small">{status.error === "ENGINE_MISSING" ? "Engine not found" : "Engine error"}</span>}
        <span className="mw-ctl">
          <button type="button" className="mw-btn" onClick={() => win("full")} aria-label="Open the full window" title="Open the full window"><Maximize2 size={12} strokeWidth={2} /></button>
          <button type="button" className="mw-btn close" onClick={() => win("close")} aria-label="Close to the tray" title="Close to the tray"><X size={13} strokeWidth={2} /></button>
        </span>
      </header>
      <div className="mw-track" ref={track} onScroll={onScroll} role="region" aria-roledescription="carousel" aria-label="Quick look">
        {slides.map((s, i) => (
          <section key={s.id} id={`mw-panel-${s.id}`} className={`mw-card${s.tone ? ` ${s.tone}` : ""}`}
            role="tabpanel" aria-labelledby={`mw-tab-${s.id}`} aria-hidden={i !== at}>
            <span className="mw-kicker"><span className="mw-ic"><s.Icon size={13} strokeWidth={2} /></span>{s.label}</span>
            <b className="mw-big">{s.big}</b>
            <span className="mw-sub">{s.sub}</span>
            <button type="button" className="mw-open" tabIndex={i === at ? 0 : -1} onClick={() => switchTo("main", s.go)}>
              Open {s.open}
              <ChevronRight size={12} strokeWidth={2} />
            </button>
          </section>
        ))}
      </div>
      <footer className="mw-foot">
        <button type="button" className="mw-btn" onClick={() => to(at - 1)} aria-label="Previous"><ChevronLeft size={14} strokeWidth={2} /></button>
        <span className="mw-dots" role="tablist" aria-label="Cards">
          {slides.map((s, i) => (
            <button
              key={s.id}
              id={`mw-tab-${s.id}`}
              type="button"
              role="tab"
              aria-selected={i === at}
              aria-controls={`mw-panel-${s.id}`}
              tabIndex={i === at ? 0 : -1}
              aria-label={s.label}
              onClick={() => to(i)}
            />
          ))}
        </span>
        <button type="button" className="mw-btn" onClick={() => to(at + 1)} aria-label="Next"><ChevronRight size={14} strokeWidth={2} /></button>
      </footer>
    </div>
  );
}
