import { useEffect, useId, useRef, useState } from "react";
import { BookOpen, Cpu, Globe } from "lucide-react";
import { cancelInstall, footnote, footnoteFresh, invalidateCache, mb, num, pollVisible, restartApp, shortDate } from "./data.js";
import { gpuView, runningWorkers } from "./gpu.js";
import {
  activeIndexJobs,
  canBuildIndex,
  corporaDirView,
  corpusName,
  corpusState,
  folderIndexing,
  indexState,
  partitionOwnCorpora,
  sameCorpusPath as samePath,
  siteCrawling,
} from "./corpora.js";
import { PathPill, Switch, Tip, Trash, clip, toast } from "./ui.jsx";
import { ChooseCorporaDir, ImportCorpus, IndexLocalFolder } from "./Folders.jsx";
import { UNUSED, groupDocs } from "./docGroups.js";
import {
  autoDocsConsentLabel,
  autoDocsOffReason,
  canApprovePending,
  formatLibList,
  passiveDocJobs,
  pendingAutoDocs,
  promptTitle,
  quarantinedCount,
  quarantinedSummary,
} from "./autoDocs.js";

const EFFORTS = [
  { id: "low", label: "Low", tip: "Low: 1–2 threads. Keeps CPU load light while you work." },
  { id: "medium", label: "Medium", tip: "Medium: half the physical cores (default). Busy, not hammered." },
  { id: "high", label: "High", tip: "High: every physical core except one Performance core. Fastest." },
];

/** The Pause / Play pictogram inside `.stat-ic`: both marks stay mounted so CSS transitions their scale, rotation and
 * opacity on `--spring`, and hovering squeezes the pause bars or nudges the play wedge forward. */
function EmbedPicto() {
  return (
    <svg className="embed-svg" viewBox="0 0 14 14" width="13" height="13" fill="currentColor" aria-hidden="true">
      <g className="g-pause">
        <rect className="bar-l" x="3.3" y="2.8" width="2.4" height="8.4" rx="1.1" />
        <rect className="bar-r" x="8.3" y="2.8" width="2.4" height="8.4" rx="1.1" />
      </g>
      <path
        className="g-play"
        d="M4.2 3.1c0-.7.75-1.12 1.35-.76l6.1 3.9c.58.37.58 1.15 0 1.52l-6.1 3.9c-.6.36-1.35-.06-1.35-.76V3.1Z"
      />
    </svg>
  );
}

/** Animated globe/offline pictogram pill toggling `library.crawler_enabled` (#135). */
function CrawlerStatPicto({ enabled, locked, busy, onToggle }) {
  const tip = locked
    ? `Web crawler is ${enabled ? "on" : "off"} (set by your company policy).`
    : enabled
      ? "Web crawler is on. Click to block outbound doc crawls and run Library strictly offline."
      : "Offline mode: web crawling and live doc fetches are blocked. Click to re-enable web crawling.";
  const label = enabled
    ? "Web crawler: On (click to turn off)"
    : "Offline mode: web crawler off (click to turn on)";
  return (
    <Tip side="bottom" tip={tip}>
      <button
        type="button"
        className={`stat crawler-stat${enabled ? " on" : " warn"}${locked ? " locked" : ""}`}
        aria-label={label}
        aria-pressed={!enabled}
        disabled={busy || locked}
        onClick={onToggle}
      >
        <span className="stat-ic" aria-hidden="true">
          <svg className="crawler-svg" viewBox="0 0 16 16" width="13" height="13" fill="none" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round">
            <circle cx="8" cy="8" r="5.5" />
            <ellipse cx="8" cy="8" rx="2.3" ry="5.5" />
            <path d="M2.8 8h10.4" />
            <path className="crawler-slash" pathLength="1" d="M2.8 13.2 13.2 2.8" />
          </svg>
        </span>
        <span>{enabled ? "Web crawler: On" : "Offline (crawler off)"}</span>
      </button>
    </Tip>
  );
}

/** A confirming click this soon after arming is the second half of a double-click, not a confirmation. */
const CONFIRM_AFTER_MS = 400;

/** Compact animated broom pictogram pill to clear every missing corpus registration (#122). Like the row Trash, a first
 * click arms it and a second clears, since one click unregisters many entries at once; a double-click or a held Enter
 * (key auto-repeat) only arms it, and it disarms after a few seconds, on Escape, on blur or when the count changes. */
function ClearMissingPicto({ count, busy, onClear }) {
  const [armed, setArmed] = useState(false);
  const armedAt = useRef(0);
  const repeating = useRef(false);
  useEffect(() => {
    if (!armed) return;
    const t = setTimeout(() => setArmed(false), 4000);
    return () => clearTimeout(t);
  }, [armed]);
  useEffect(() => setArmed(false), [count]);
  const what = `${num(count)} missing ${count === 1 ? "corpus" : "corpora"}`;
  const tip = busy
    ? `Clearing ${num(count)} missing…`
    : armed
      ? `Click again to unregister ${what}; files stay on disk`
      : `Clear ${what} (unregisters entries; files stay on disk)`;
  const label = busy
    ? `Clearing ${num(count)} missing corpora`
    : armed
      ? `Click again to clear ${what}`
      : `Clear ${what}`;
  return (
    <Tip tip={tip}>
      <button
        type="button"
        className={`stat clear-missing-stat warn${armed ? " armed" : ""}${busy ? " busy" : ""}`}
        aria-label={label}
        disabled={busy}
        onBlur={() => setArmed(false)}
        onKeyDown={(e) => {
          if (e.repeat) repeating.current = true;
          if (e.key === "Escape") setArmed(false);
        }}
        onKeyUp={() => {
          repeating.current = false;
        }}
        onClick={(e) => {
          if (busy || repeating.current) return;
          if (!armed) {
            armedAt.current = e.timeStamp;
            setArmed(true);
          } else if (e.detail <= 1 && e.timeStamp - armedAt.current >= CONFIRM_AFTER_MS) {
            setArmed(false);
            onClear();
          }
        }}
      >
        <span className="stat-ic" aria-hidden="true">
          <svg className="sweep-svg" viewBox="0 0 16 16" width="13" height="13" fill="none" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round" strokeLinejoin="round">
            <g className="g-sweep">
              <path d="M11.8 2.2 7.6 6.4" />
              <path d="M5.4 6.1 9.9 10.6 7.5 13.5 2.5 8.5Z" />
              <path d="M4.2 10.2 3.1 11.4M6 12 4.8 13.1" />
            </g>
          </svg>
        </span>
        <span className="clear-missing-count">{num(count)}</span>
      </button>
    </Tip>
  );
}

const pct = (d) => (d.total ? Math.floor((100 * d.done) / d.total) : null);

function DocState({ d, paused }) {
  const p = pct(d);
  const q = quarantinedCount(d);
  const qPages = d.quarantined_pages ?? [];
  const qTip = qPages.length
    ? `${num(q)} ${q === 1 ? "page" : "pages"} quarantined: ${qPages.slice(0, 3).map((x) => `${x.url} (${x.reason})`).join("; ")}${qPages.length > 3 ? ` +${qPages.length - 3} more` : ""}`
    : `${num(q)} ${q === 1 ? "page" : "pages"} quarantined and excluded from search`;
  const badge = q > 0 && (
    <Tip tip={qTip}>
      <span className="state-dot warn">{num(q)} quarantined</span>
    </Tip>
  );
  let main;
  if (d.state === "ready") main = <span className="state-dot">Ready</span>;
  else if (d.state === "queued") main = <span className="state-dot idle">{paused ? "Paused" : "Queued"}</span>;
  else if (d.state === "embedding" || String(d.state).startsWith("embedding "))
    main = (
      <span className="doc-progress">
        <span className="shimmer">{p != null ? `${p} %` : "Embedding"}</span>
        {p != null && <progress value={d.done} max={d.total} aria-label={`${d.site} embedding ${p} %`} />}
      </span>
    );
  else main = <span className="state-dot idle">{p != null ? `Paused at ${p} %` : "Keyword only"}</span>;
  return q > 0 ? <span className="doc-progress">{main}{badge}</span> : main;
}

/** The Index column (#425): the keyword search index's state, explained in its tooltip. */
function IndexCell({ index, building }) {
  const st = indexState(index, building);
  return (
    <Tip tip={st.tip}>
      <span className={`state-dot index-state${st.tone ? ` ${st.tone}` : ""}`}>
        <span className="sr-only">Search index: </span>
        {st.tone === "busy" ? <span className="shimmer">{st.label}</span> : st.label}
      </span>
    </Tip>
  );
}

/** Build index (#425): sits just before the row's Trash. Spins while the engine builds; off while the row is busy,
 * crawled or already building. */
function BuildIndex({ what, index, building, busy, crawling, onBuild }) {
  const can = canBuildIndex(index, { building, busy, crawling });
  const st = indexState(index, building);
  const tip = building || index === "building"
    ? "Building the search index…"
    : crawling
      ? "Being crawled or indexed: build the search index when it ends"
      : index == null
        ? "This corpus has no search index to build"
        : `${st.tip} Click to build it now.`;
  return (
    <Tip tip={tip}>
      <button type="button" className={`idx-btn${building ? " busy" : ""}`} disabled={!can}
        aria-label={building ? `Building search index for ${what}` : `Build search index for ${what}`}
        aria-busy={building || undefined}
        onClick={(e) => {
          e.stopPropagation();
          if (can) onBuild();
        }}>
        <svg viewBox="0 0 24 24" width="15" height="15" aria-hidden="true" fill="none" stroke="currentColor" strokeWidth="1.8"
          strokeLinecap="round" strokeLinejoin="round">
          <g className="spin"><path d="M20 12a8 8 0 1 1-2.34-5.66" /><path d="M20 4.5v4.2h-4.2" /></g>
        </svg>
      </button>
    </Tip>
  );
}

function DocRow({ d, paused, busy, building, crawling, onRemove, onBuild }) {
  const users = d.used_by ?? [];
  return (
    <li className="line-row surface sq lit">
      <span className="cell-name">{d.site}</span>
      <span className="cell-dim mono">{clip(d.version, 12)}</span>
      <DocState d={d} paused={paused} />
      {d.used_by && (
        <Tip tip={users.length ? users.join(", ") : null}>
          <span className="cell-dim">{users.length ? `${users.length} ${users.length === 1 ? "project" : "projects"}` : "–"}</span>
        </Tip>
      )}
      <IndexCell index={d.index} building={building} />
      <span className="num-r mono small">{d.pages != null ? num(d.pages) : "–"}</span>
      <span className="num-r mono small">{d.bytes != null ? mb(d.bytes) : "–"}</span>
      <span className="num-r mono small dimmed">
        {d.modified_unix ? shortDate(new Date(d.modified_unix * 1000).toISOString().slice(0, 10)) : "–"}
      </span>
      <span className="row-actions">
        <BuildIndex what={`${d.site} ${d.version}`} index={d.index} building={building} busy={busy} crawling={crawling}
          onBuild={() => onBuild(d)} />
        <Trash what={`${d.site} ${d.version}`} busy={busy} onConfirm={() => onRemove(d)} />
      </span>
    </li>
  );
}

export default function Library({ status: parentStatus, refresh }) {
  const [round, setRound] = useState(0);
  const [state, setState] = useState({ loading: true });
  const [busyPath, setBusyPath] = useState(null);
  const [busyDoc, setBusyDoc] = useState(null);
  const [buildingIdx, setBuildingIdx] = useState(() => new Set());
  const [pruning, setPruning] = useState(false);
  const [pruneError, setPruneError] = useState(null);
  const [ctlBusy, setCtlBusy] = useState(false);
  const [crawlerBusy, setCrawlerBusy] = useState(false);
  const [indexing, setIndexing] = useState(null);
  const [indexError, setIndexError] = useState(null);
  const [dirBusy, setDirBusy] = useState(false);
  const [liveJobs, setLiveJobs] = useState(null);
  const prevExternalJobs = useRef(0);
  const parentStatusRef = useRef(parentStatus);
  parentStatusRef.current = parentStatus;
  const sliderRef = useRef(null);
  const anchor = `--effort-${useId().replace(/[^a-zA-Z0-9_-]/g, "")}`;

  useEffect(() => {
    if (!parentStatus) return;
    setState((s) => (s.status === parentStatus ? s : { ...s, status: parentStatus }));
  }, [parentStatus]);

  useEffect(() => {
    let live = true;
    setState((s) => ({ ...s, loading: true, error: null }));
    const knownStatus = parentStatusRef.current;
    Promise.all([
      footnote("corpora"),
      footnote("docs", "list").catch(() => ({ docs: [] })),
      footnote("options").catch(() => ({ options: [] })),
      knownStatus ? Promise.resolve(knownStatus) : footnote("status").catch(() => null),
      footnote("jobs").catch(() => ({ jobs: [] })),
      footnote("docs", "auto").catch(() => ({ enabled: true, projects: [] })),
    ]).then(
      ([data, docs, opts, st, jobsRes, autoRes]) => {
        if (!live) return;
        const findOpt = (k) => (opts.options ?? []).find((o) => o.key === k);
        const pausedOpt = findOpt("library.embed_paused");
        const effortOpt = findOpt("library.embed_effort");
        const autoOpt = findOpt("library.auto_docs");
        const crawlerOpt = findOpt("library.crawler_enabled");
        setState({
          loading: false,
          data,
          docs: docs.docs ?? [],
          options: opts.options ?? [],
          status: parentStatusRef.current ?? st ?? null,
          jobs: jobsRes?.jobs ?? [],
          autoDocs: autoRes ?? { enabled: true, projects: [] },
          autoEnabled: Boolean(autoOpt?.value ?? autoRes?.enabled ?? true),
          autoLocked: Boolean(autoOpt?.locked),
          crawlerEnabled: Boolean(crawlerOpt?.value ?? autoRes?.crawler_enabled ?? true),
          crawlerLocked: Boolean(crawlerOpt?.locked),
          paused: Boolean(pausedOpt?.value ?? docs.paused ?? false),
          pausedLocked: Boolean(pausedOpt?.locked),
          effort: String(effortOpt?.value ?? docs.effort ?? "medium"),
          effortLocked: Boolean(effortOpt?.locked),
        });
      },
      (error) => live && setState({ loading: false, error: String(error) }),
    );
    return () => { live = false; };
  }, [round]);

  const toggleCrawler = async () => {
    if (crawlerBusy || state.crawlerLocked) return;
    const next = !state.crawlerEnabled;
    setCrawlerBusy(true);
    setState((s) => ({ ...s, crawlerEnabled: next }));
    try {
      await footnote("config", "set", "library.crawler_enabled", String(next));
      toast(next
        ? "Web crawler enabled."
        : "Offline mode on: outbound web doc crawling is disabled.");
      setRound((r) => r + 1);
    } catch (e) {
      toast(String(e), "warn");
      setState((s) => ({ ...s, crawlerEnabled: !next }));
    } finally {
      setCrawlerBusy(false);
    }
  };

  const togglePause = async () => {
    const next = !state.paused;
    setCtlBusy(true);
    setState((s) => ({ ...s, paused: next }));
    try {
      await footnote("config", "set", "library.embed_paused", String(next));
      setRound((r) => r + 1);
    } catch (e) {
      toast(String(e), "warn");
      setState((s) => ({ ...s, paused: !next }));
    } finally {
      setCtlBusy(false);
    }
  };

  const chooseEffort = async (next) => {
    if (next === state.effort || state.effortLocked) return;
    const prev = state.effort;
    setState((s) => ({ ...s, effort: next }));
    try {
      await footnote("config", "set", "library.embed_effort", next);
    } catch (e) {
      toast(String(e), "warn");
      setState((s) => ({ ...s, effort: prev }));
    }
  };

  const onEffortKey = (e) => {
    const idx = Math.max(0, EFFORTS.findIndex((x) => x.id === state.effort));
    let nextIdx = null;
    if (e.key === "ArrowRight" || e.key === "ArrowUp") nextIdx = (idx + 1) % EFFORTS.length;
    else if (e.key === "ArrowLeft" || e.key === "ArrowDown") nextIdx = (idx + EFFORTS.length - 1) % EFFORTS.length;
    else if (e.key === "Home") nextIdx = 0;
    else if (e.key === "End") nextIdx = EFFORTS.length - 1;
    if (nextIdx !== null) {
      e.preventDefault();
      const target = EFFORTS[nextIdx].id;
      chooseEffort(target);
      requestAnimationFrame(() =>
        sliderRef.current?.querySelector(`[data-effort="${target}"]`)?.focus(),
      );
    }
  };

  // Re-read while a site crawls or embeds, so its percentage moves.
  const activeJobs = passiveDocJobs(state.jobs);
  const corporaDir = corporaDirView(state.options, state.data);
  const runningIndexJobs = activeIndexJobs(liveJobs ?? state.jobs);
  const watchingIndex = indexing !== null || runningIndexJobs.length > 0;
  // Another process building an index (#425): re-read until it is built.
  const indexBuilding = (state.docs ?? []).some((d) => d.index === "building")
    || (state.data?.corpora ?? []).some((c) => c.index === "building");
  const embedding = indexBuilding || activeJobs.length > 0 || (state.docs ?? []).some(
    (d) => d.state === "embedding" || d.state === "queued" || String(d.state).startsWith("embedding "),
  );
  useEffect(() => {
    if (!embedding) return;
    return pollVisible(() => {
      invalidateCache(["corpora", "docs"]);
      setRound((r) => r + 1);
    }, 5000);
  }, [embedding]);

  useEffect(() => {
    const ext = runningIndexJobs.length;
    if (prevExternalJobs.current > 0 && ext === 0 && !indexing) {
      setLiveJobs(null);
      setRound((r) => r + 1);
      refresh?.(["status"]);
    }
    prevExternalJobs.current = ext;
  }, [runningIndexJobs.length, indexing, refresh]);

  useEffect(() => {
    if (!watchingIndex) {
      setLiveJobs(null);
      return;
    }
    let active = true;
    const stop = pollVisible(
      () => footnote("jobs").then((j) => active && setLiveJobs(j?.jobs ?? []), () => {}),
      900,
      { immediate: true },
    );
    return () => {
      active = false;
      stop();
    };
  }, [watchingIndex]);

  const startIndexFolder = (folderPath) => {
    if (indexing) return;
    const name = corpusName(folderPath);
    setIndexError(null);
    setIndexing({ folder: folderPath, name });
    footnote("corpora", "index", folderPath)
      .then((r) => {
        const total = Number(r?.indexed ?? 0) + Number(r?.unchanged ?? 0);
        toast(`Indexed ${num(total)} ${total === 1 ? "file" : "files"} from ${r?.name ?? name}.`);
        setRound((n) => n + 1);
        refresh?.(["status"]);
      })
      .catch((e) => {
        const msg = String(e);
        setIndexError(msg);
        toast(msg, "warn");
      })
      .finally(() => setIndexing(null));
  };

  const resetCorporaDir = async () => {
    if (dirBusy || corporaDir.locked) return;
    setDirBusy(true);
    try {
      await footnote("config", "set", "library.corpora_dir", "");
      toast("Reset local corpora storage to the default folder.");
      setRound((n) => n + 1);
      refresh?.(["status"]);
    } catch (e) {
      toast(String(e), "warn");
    } finally {
      setDirBusy(false);
    }
  };

  const remove = async (path) => {
    setBusyPath(path);
    try {
      await footnote("corpora", "remove", path);
      setRound((r) => r + 1);
      refresh?.(["status"]);
    } catch (e) {
      setState((s) => ({ ...s, error: String(e) }));
    } finally {
      setBusyPath(null);
    }
  };

  const removeDoc = async (doc) => {
    const key = `${doc.site}@${doc.version}`;
    setBusyDoc(key);
    try {
      await footnote("docs", "remove", doc.site, "--version", doc.version);
      toast(`Removed ${doc.site} (${doc.version}).`);
      setRound((r) => r + 1);
      refresh?.(["status"]);
    } catch (e) {
      toast(String(e), "warn");
    } finally {
      setBusyDoc(null);
    }
  };

  /** Build one corpus's keyword search index (#425); `key` marks its row busy until the engine answers. */
  const buildIndex = async (key, args, what) => {
    if (buildingIdx.has(key)) return;
    setBuildingIdx((s) => new Set(s).add(key));
    try {
      const r = await footnote(...args);
      const st = r?.built?.[0]?.index ?? r?.index;
      toast(st === "building" ? `The search index for ${what} is already being built.` : `Built the search index for ${what}.`);
    } catch (e) {
      toast(String(e), "warn");
    } finally {
      setBuildingIdx((s) => {
        const next = new Set(s);
        next.delete(key);
        return next;
      });
      setRound((n) => n + 1);
    }
  };
  const buildDocIndex = (d) =>
    buildIndex(`${d.site}@${d.version}`, ["docs", "reindex", d.site, "--version", d.version], `${d.site} ${d.version}`);

  const pruneMissing = async () => {
    if (pruning) return;
    setPruning(true);
    setPruneError(null);
    try {
      const res = await footnote("corpora", "prune", "--missing");
      const n = Number(res?.count ?? 0);
      const unchecked = Number(res?.unchecked ?? 0);
      const kept = unchecked > 0
        ? ` ${num(unchecked)} could not be checked (no permission, or the drive or share is away) and ${unchecked === 1 ? "stays" : "stay"} listed.`
        : "";
      toast(
        (n > 0 ? `Cleared ${num(n)} missing ${n === 1 ? "corpus" : "corpora"}.` : "No missing corpora to clear.") + kept,
        n === 0 && unchecked > 0 ? "warn" : "ok",
        { sticky: unchecked > 0 },
      );
      setRound((r) => r + 1);
      refresh?.(["status"]);
    } catch (e) {
      setPruneError(String(e));
    } finally {
      setPruning(false);
    }
  };

  const docs = state.docs ?? [];
  // `docs add` also registers each site as a corpus: list it once, as a doc site.
  const { own, missingCount } = partitionOwnCorpora(state.data?.corpora, docs);
  const ready = docs.filter((d) => d.state === "ready").length;
  const pages = docs.reduce((n, d) => n + (d.pages ?? 0), 0);
  const usage = docs.some((d) => Array.isArray(d.used_by));
  const groups = groupDocs(docs);

  return (
    <div className="body library">
      {state.error ? (
        <p className="empty warn" role="alert">{state.error}</p>
      ) : state.loading && !state.data ? (
        <span className="skel big" />
      ) : (
        <>
          <section className="hero lglass sq">
            <div>
              <div className="kicker">Library</div>
              <div className="big">{num(docs.length)} <span className="dimmed" style={{ fontSize: 18, fontWeight: 600 }}>{docs.length === 1 ? "doc site" : "doc sites"}</span></div>
              <div className="sub">
                {state.crawlerEnabled
                  ? <>Indexed once per machine with <code>footnote docs add</code> and searched by every project.</>
                  : "Offline mode: web crawling is off. Index local folders or import Footnote corpora below."}
              </div>
            </div>
            <div className="kpis">
              <div className="kpi"><span><Globe size={12} strokeWidth={1.9} /> Ready</span><b className={ready === docs.length ? "ok" : "warn"}>{num(ready)}<span className="dimmed"> / {num(docs.length)}</span></b></div>
              <div className="kpi"><span>Pages cached</span><b>{num(pages)}</b></div>
              {own.length > 0 && <div className="kpi"><span><BookOpen size={12} strokeWidth={1.9} /> Your corpora</span><b>{num(own.length)}</b></div>}
            </div>
            <div className="stats lib-stats">
              <CrawlerStatPicto
                enabled={state.crawlerEnabled}
                locked={state.crawlerLocked}
                busy={crawlerBusy}
                onToggle={toggleCrawler}
              />
              <Tip side="bottom" tip={state.paused
                ? "Resume from the last committed batch."
                : "Pause after the current batch finishes."}>
                <button
                  type="button"
                  className={`stat embed-stat${state.paused ? " warn" : " on"}`}
                  disabled={ctlBusy || state.pausedLocked}
                  onClick={togglePause}
                >
                  <span className="stat-ic"><EmbedPicto /></span>
                  <span>{state.paused ? "Resume embedding" : "Pause embedding"}</span>
                </button>
              </Tip>
              <div className={`effort-stat${state.effortLocked ? " locked" : ""}`}>
                <span className="stat-ic" aria-hidden="true"><Cpu size={13} strokeWidth={1.9} /></span>
                <span id="effort-lbl" className="effort-label">CPU effort</span>
                <div
                  ref={sliderRef}
                  className="effort-track"
                  role="radiogroup"
                  aria-labelledby="effort-lbl"
                  style={{ "--effort-anchor": anchor }}
                  onKeyDown={onEffortKey}
                >
                  {EFFORTS.map((e) => {
                    const active = state.effort === e.id;
                    return (
                      <Tip key={e.id} tip={e.tip}>
                        <button
                          type="button"
                          role="radio"
                          data-effort={e.id}
                          aria-checked={active}
                          tabIndex={active ? 0 : -1}
                          disabled={state.effortLocked}
                          className="effort-stop"
                          onClick={() => chooseEffort(e.id)}
                        >
                          {e.label}
                        </button>
                      </Tip>
                    );
                  })}
                  <span className="effort-thumb" aria-hidden="true" />
                </div>
              </div>
            </div>
          </section>

          <GpuEmbedding
            status={state.status}
            options={state.options}
            jobs={state.jobs}
            onChanged={() => { setRound((r) => r + 1); refresh?.(["status"]); }}
          />

          <AutoDocsPanel
            autoDocs={state.autoDocs}
            autoEnabled={state.autoEnabled}
            autoLocked={state.autoLocked}
            crawlerEnabled={state.crawlerEnabled}
            activeJobs={activeJobs}
            onChanged={() => { setRound((r) => r + 1); refresh?.(["status"]); }}
          />

          {groups.map((g) => {
            const rows = (
              <div className={`docs${usage ? " used" : ""}`}>
                <div className="row-head" aria-hidden="true">
                  <span>Site</span><span>Version</span><span>State</span>{usage && <span>Used by</span>}<span>Index</span>
                  <span className="num-r">Pages</span><span className="num-r">Size</span><span className="num-r">Updated</span><span />
                </div>
                <ul className="rows" aria-label={g.name ?? "Doc sites"}>
                  {g.docs.map((d) => {
                    const key = `${d.site}@${d.version}`;
                    return (
                      <DocRow key={key} d={d} paused={state.paused} busy={busyDoc === key} building={buildingIdx.has(key)}
                        crawling={siteCrawling(liveJobs ?? state.jobs, d.site)} onRemove={removeDoc} onBuild={buildDocIndex} />
                    );
                  })}
                </ul>
              </div>
            );
            const heading = <>{g.name ?? "Doc sites"}<span className="count">{g.docs.length}</span></>;
            return g.name === UNUSED ? (
              <details key={g.name} className="group sub lib-group">
                <summary className="heading">{heading}</summary>
                <p className="dimmed small">No registered project's manifest names these. Remove old versions with <code>footnote docs prune</code>.</p>
                {rows}
              </details>
            ) : (
              <section key={g.name ?? "docs"} className="group sub lib-group" aria-label={g.name ?? "Doc sites"}>
                <h2 className="heading">{heading}</h2>
                {rows}
              </section>
            );
          })}

          <section className="group sub lib-group" aria-labelledby="own-title">
            <div className="own-head">
              <h2 id="own-title" className="heading">Your corpora<span className="count">{own.length}</span></h2>
              <div className="own-actions">
                <IndexLocalFolder
                  onStart={startIndexFolder}
                  busy={Boolean(indexing)}
                  disabled={dirBusy}
                  corporaDir={corporaDir.path}
                  corporaDirLocked={corporaDir.locked}
                />
                <ImportCorpus done={() => { setRound((r) => r + 1); refresh?.(["status"]); }} />
                {missingCount > 0 && (
                  <ClearMissingPicto count={missingCount} busy={pruning} onClear={pruneMissing} />
                )}
              </div>
            </div>
            <p className="dimmed small">
              Folders you indexed locally and Footnote-created <code>.db</code> / <code>.fnbundle</code> corpora. Removing one unregisters it; the file stays on disk.
            </p>
            {corporaDir.path && (
              <div className="corpora-dir-bar">
                <span className="dimmed small">Storage</span>
                <PathPill path={corporaDir.path} keep={2} />
                {!corporaDir.locked ? (
                  <>
                    <ChooseCorporaDir
                      currentDir={corporaDir.path}
                      disabled={Boolean(indexing) || dirBusy}
                      onChanged={() => { setRound((r) => r + 1); refresh?.(["status"]); }}
                    />
                    {corporaDir.isCustom && (
                      <button type="button" className="btn btn-sm" disabled={Boolean(indexing) || dirBusy} onClick={resetCorporaDir}>
                        Reset
                      </button>
                    )}
                  </>
                ) : (
                  <span className="dimmed small">Locked by policy</span>
                )}
              </div>
            )}
            {corporaDir.locked && corporaDir.reason && (
              <p className="policy" role="status"><strong>Your company's policy:</strong> {corporaDir.reason}</p>
            )}
            {runningIndexJobs.length > 0 ? (
              <ul className="rows index-jobs" aria-label="Indexing local folders">
                {runningIndexJobs.map((j) => (
                  <li key={j.id} className="line-row surface sq lit index-job-row">
                    <span className="cell-name">Indexing {clip(j.label, 32)}</span>
                    <span className="shimmer small">
                      {j.done != null ? `${num(j.done)} ${j.unit ?? "files"}` : "Scanning…"}
                    </span>
                  </li>
                ))}
              </ul>
            ) : indexing && (
              <ul className="rows index-jobs" aria-label="Indexing local folders">
                <li className="line-row surface sq lit index-job-row">
                  <span className="cell-name">Indexing {clip(indexing.name, 32)}</span>
                  <span className="shimmer small">Scanning…</span>
                </li>
              </ul>
            )}
            {indexError && <p className="copy warn small" role="alert">{indexError}</p>}
            {pruneError && <p className="copy warn small" role="alert">{pruneError}</p>}
            {own.length === 0 ? (
              <p className="empty">
                No local corpora yet. Use <strong>Index folder</strong> for Markdown, text, PDF or Office docs offline, or <strong>Import .db / bundle</strong> for a Footnote-indexed file (arbitrary third-party SQLite databases cannot be read).
              </p>
            ) : (
              <div className="corpora">
                <div className="row-head" aria-hidden="true"><span>Corpus</span><span>Database</span><span>State</span><span>Index</span><span /></div>
                <ul className="rows" aria-label="Your corpora">
                  {own.map((c) => {
                    const name = corpusName(c.path);
                    const st = corpusState(c);
                    return (
                      <li key={c.path} className="line-row surface sq lit">
                        <Tip tip={name.length > 32 ? name : null}><span className="cell-name">{clip(name, 32)}</span></Tip>
                        <span><PathPill path={c.path} keep={2} missing={c.exists === false} /></span>
                        <Tip tip={st.tip}><span className={`state-dot${st.tone ? ` ${st.tone}` : ""}`}>{st.label}</span></Tip>
                        <IndexCell index={c.index} building={buildingIdx.has(c.path)} />
                        <span className="row-actions">
                          <BuildIndex what={name} index={c.index} building={buildingIdx.has(c.path)} busy={busyPath === c.path}
                            crawling={folderIndexing(liveJobs ?? state.jobs, c.path)}
                            onBuild={() => buildIndex(c.path, ["corpora", "reindex", c.path], name)} />
                          <Trash what={name} busy={busyPath === c.path} onConfirm={() => remove(c.path)} />
                        </span>
                      </li>
                    );
                  })}
                </ul>
              </div>
            )}
          </section>
        </>
      )}
    </div>
  );
}

/** Opt-in GPU bulk embedding add-on (#677): shown only when a discrete GPU is detected. Checks Vulkan driver
 * readiness before downloading, streams progress from `jobs`, and runs a clean daemon + app restart (silent when
 * nothing is running, confirmed by the user otherwise). */
function GpuEmbedding({ status, options, jobs, onChanged }) {
  const view = gpuView(status, options, jobs);
  const [pendingToggle, setPendingToggle] = useState(null);
  const busy = pendingToggle !== null;
  const cancelling = useRef(false);
  const [progress, setProgress] = useState(null);
  const [error, setError] = useState(null);
  const [restartAsk, setRestartAsk] = useState(null); // { next: boolean, reason: string } | null
  const [restarting, setRestarting] = useState(false);
  const toggleRef = useRef(null);

  const externalRunning = Boolean(view.activeJob);
  const downloading = pendingToggle === true || externalRunning;
  const liveProgress = progress ?? (view.activeJob ? { done: view.activeJob.done, total: view.activeJob.total } : null);

  useEffect(() => {
    if (!downloading) return;
    let active = true;
    const stop = pollVisible(
      () =>
        footnote("jobs").then((j) => {
          if (!active) return;
          const job = (j?.jobs ?? []).find((x) => x.kind === "gpu.download" && x.state === "running");
          if (job) setProgress({ done: job.done, total: job.total });
        }, () => {}),
      400,
    );
    return () => {
      active = false;
      stop();
    };
  }, [downloading]);

  if (!view.discrete) return null;

  const finishRestart = async (next) => {
    const [latestStatus, latestJobs] = await Promise.all([
      footnoteFresh("status").catch(() => status),
      footnote("jobs").catch(() => ({ jobs })),
    ]);
    const workers = runningWorkers(latestStatus, latestJobs?.jobs ?? jobs);
    if (!workers.any) {
      setRestarting(true);
      try {
        await restartApp();
        toast(next ? "GPU embedding enabled." : "Switched document embedding back to the CPU.");
      } catch (e) {
        setError(String(e));
      } finally {
        setRestarting(false);
        onChanged?.();
      }
      return;
    }
    setRestartAsk({ next, reason: workers.reason });
  };

  const onToggle = async (next) => {
    if (!view.canToggle || busy || restarting) return;
    setError(null);
    cancelling.current = false;
    setProgress(null);
    setRestartAsk(null);
    setPendingToggle(next);
    try {
      await footnote("gpu", next ? "enable" : "disable");
      await finishRestart(next);
    } catch (e) {
      if (!cancelling.current) {
        const message = String(e);
        setError(message.includes("does not match the release checksum")
          ? "The downloaded GPU add-on failed verification. Try downloading it again."
          : message);
      }
      onChanged?.();
    } finally {
      setPendingToggle(null);
      setProgress(null);
    }
  };

  const cancelDownload = () => {
    cancelling.current = true;
    cancelInstall().catch((e) => setError(String(e)));
  };

  const dismissRestart = () => {
    setRestartAsk(null);
    onChanged?.();
    requestAnimationFrame(() => toggleRef.current?.focus());
  };

  const doRestart = async () => {
    setRestarting(true);
    setError(null);
    try {
      await restartApp();
      setRestartAsk(null);
      toast(restartAsk?.next ? "Restarted with GPU embedding." : "Restarted with CPU embedding.");
      onChanged?.();
    } catch (e) {
      setError(String(e));
    } finally {
      setRestarting(false);
    }
  };

  const dlPct = liveProgress?.total ? Math.min(100, Math.round((100 * (liveProgress.done ?? 0)) / liveProgress.total)) : null;

  return (
    <section className="card setting sq lit gpu-setting" aria-labelledby="gpu-embed-title">
      <div className="title">
        <h2 id="gpu-embed-title">Embed documents on the GPU</h2>
        {view.locked ? (
          <span className="locked">
            <svg aria-hidden="true" width="12" height="12" viewBox="0 0 12 12">
              <rect x="2" y="5.5" width="8" height="5.5" rx="1.5" fill="currentColor" />
              <path d="M4 5.5V4a2 2 0 0 1 4 0v1.5" fill="none" stroke="currentColor" strokeWidth="1.3" />
            </svg>
            {view.enabled ? "On" : "Off"}, set by your company
          </span>
        ) : (
          <span className="toggle">
            {view.activeLabel && !restartAsk && <span className="state-dot">{view.activeLabel}</span>}
            <span aria-hidden="true">
              {downloading ? "Downloading" : restartAsk ? "Restart required" : !view.canToggle ? "Unavailable" : view.enabled ? "On" : "Off"}
            </span>
            <Switch
              innerRef={toggleRef}
              checked={restartAsk?.next ?? view.enabled}
              labelledBy="gpu-embed-title"
              disabled={!view.canToggle || busy || downloading || restarting || Boolean(restartAsk)}
              onChange={onToggle}
            />
          </span>
        )}
      </div>

      {view.locked && view.policyReason && (
        <p className="policy"><strong>Your company's policy:</strong> {view.policyReason}</p>
      )}

      <p className="copy">
        When enabled, Footnote uses <strong>{view.gpuName}</strong> to embed Library documents in bulk and downloads{" "}
        <code className="mono">ggml-vulkan.dll</code> with SHA-256 verification.
      </p>
      <p className="copy cost">
        <strong>Warning.</strong> The GPU is shared with games and video while a Library embeds; queries stay on the CPU.
      </p>

      {!view.vulkanDriver && (
        <p className="policy" role="status">
          <strong>Vulkan driver needed.</strong>{" "}
          {view.detail || "No Vulkan driver (vulkan-1.dll) was found. Install your GPU vendor's graphics driver to enable GPU embedding — no Vulkan SDK is needed."}
        </p>
      )}

      {view.vulkanDriver && !view.gpuModuleBuilt && (
        <p className="policy" role="status">
          <strong>Release build needed.</strong> This build cannot load GPU backend modules; install a release build to use GPU embedding.
        </p>
      )}

      {downloading && (
        <div className="gpu-progress" role="status" aria-live="polite">
          <span className="shimmer">
            Downloading and verifying <code className="mono">ggml-vulkan.dll</code>
            {dlPct != null ? ` · ${dlPct} %` : "…"}
          </span>
          <progress max={100} value={dlPct ?? undefined} aria-label="Downloading and verifying ggml-vulkan.dll" />
          <span className="mono dimmed small">
            {liveProgress?.done != null && liveProgress?.total
              ? `${mb(liveProgress.done)} / ${mb(liveProgress.total)}`
              : "Preparing download…"}
          </span>
          {busy && (
            <button type="button" className="btn" onClick={cancelDownload}>Cancel</button>
          )}
        </div>
      )}

      {restartAsk && (
        <div
          className="confirm"
          role="group"
          aria-labelledby="gpu-restart-title"
          aria-describedby="gpu-restart-desc"
          onKeyDown={(e) => e.key === "Escape" && dismissRestart()}
        >
          <p id="gpu-restart-title">
            <strong>{restartAsk.next ? "Restart Footnote to use the GPU?" : "Restart Footnote to resume on the CPU?"}</strong>
          </p>
          <p id="gpu-restart-desc">
            {restartAsk.reason} Restarting stops current background work and reopens Footnote.
          </p>
          <div className="actions">
            <button type="button" className="btn primary" disabled={restarting} onClick={doRestart}>
              {restarting ? "Restarting…" : "Restart now"}
            </button>
            <button type="button" className="btn" disabled={restarting} onClick={dismissRestart} autoFocus>
              Later
            </button>
          </div>
        </div>
      )}

      {error && (
        <p className="copy warn" role="alert">
          {error}{" "}
          {view.canToggle && !downloading && (
            <button type="button" className="btn" onClick={() => onToggle(!view.enabled)}>Try again</button>
          )}
        </p>
      )}
    </section>
  );
}

/** Auto-fetch library docs (#633): inline ask-once prompt per project, toggle for `library.auto_docs`,
 * per-project consent controls, quarantine alerts, and passive crawling/embedding job status. */
function AutoDocsPanel({ autoDocs, autoEnabled, autoLocked, crawlerEnabled = true, activeJobs, onChanged }) {
  const [busyProject, setBusyProject] = useState(null);
  const [togglingGlobal, setTogglingGlobal] = useState(false);
  const pending = pendingAutoDocs(autoDocs, crawlerEnabled);
  const projects = autoDocs?.projects ?? [];
  const qSummary = quarantinedSummary(projects);
  const approveAllowed = canApprovePending({ autoEnabled, autoLocked, crawlerEnabled });
  const offReason = autoDocsOffReason(autoEnabled, autoLocked);

  const answer = async (projectRoot, yes) => {
    setBusyProject(projectRoot);
    try {
      if (yes && !autoEnabled) {
        await footnote("config", "set", "library.auto_docs", "true");
      }
      await footnote("docs", "auto", yes ? "--yes" : "--no", projectRoot);
      toast(yes ? "Queued library docs." : "Skipped auto-fetching docs for this project.");
      onChanged?.();
    } catch (e) {
      toast(String(e), "warn");
    } finally {
      setBusyProject(null);
    }
  };

  const toggleGlobal = async (next) => {
    setTogglingGlobal(true);
    try {
      await footnote("config", "set", "library.auto_docs", String(next));
      onChanged?.();
    } catch (e) {
      toast(String(e), "warn");
    } finally {
      setTogglingGlobal(false);
    }
  };

  if (pending.length === 0 && projects.length === 0 && activeJobs.length === 0 && autoEnabled) {
    return null;
  }

  return (
    <section className="card setting sq lit" aria-labelledby="auto-docs-title">
      <div className="title">
        <h2 id="auto-docs-title">Auto-fetch project library docs</h2>
        <span className="toggle">
          <span aria-hidden="true">{autoEnabled ? "On" : "Off"}</span>
          <Switch
            checked={autoEnabled}
            labelledBy="auto-docs-title"
            disabled={autoLocked || togglingGlobal}
            onChange={toggleGlobal}
          />
        </span>
      </div>
      <p className="copy">
        After <code>footnote code-index</code> detects a project's stack, Footnote asks once before contacting registries (crates.io, PyPI, npm) and caches its docs in the background.
      </p>
      {!autoEnabled && (
        <p className="policy" role="status">
          <strong>Auto-fetch is off.</strong> {offReason}
        </p>
      )}
      {!crawlerEnabled && (
        <p className="policy" role="status">
          <strong>Web crawler is off.</strong> Online doc fetching is paused while Library is in offline mode.
        </p>
      )}
      {qSummary.count > 0 && (
        <p className="policy" role="status">
          <strong>{num(qSummary.count)} {qSummary.count === 1 ? "page" : "pages"} quarantined during auto-fetch</strong>{" "}
          ({qSummary.sites.join(", ")}). Flagged pages were excluded from local corpora.
        </p>
      )}

      {pending.map((p) => (
        <div key={p.root} className="confirm" role="region" aria-label={promptTitle(p)}>
          <p>
            <strong>{promptTitle(p)}</strong> <span className="dimmed">({p.name})</span>
          </p>
          <p className="small">
            <strong>Libraries:</strong> {formatLibList(p.libraries, 8)}
          </p>
          {p.hosts?.length > 0 && (
            <p className="small dimmed">
              <strong>Hosts to contact:</strong> <span className="mono">{p.hosts.join(", ")}</span>
            </p>
          )}
          {!autoEnabled && (
            <p className="small dimmed">
              {autoLocked
                ? "Cannot enable: library.auto_docs is locked off by policy."
                : "Approving turns on Auto-fetch and caches these docs from the hosts above."}
            </p>
          )}
          <div className="actions">
            <button
              type="button"
              className="btn primary"
              disabled={busyProject === p.root || !approveAllowed}
              onClick={() => answer(p.root, true)}
            >
              {busyProject === p.root ? "Fetching…" : autoEnabled ? "Yes, fetch docs" : "Enable & fetch docs"}
            </button>
            <button
              type="button"
              className="btn"
              disabled={busyProject === p.root}
              onClick={() => answer(p.root, false)}
            >
              No, skip
            </button>
          </div>
        </div>
      ))}

      {activeJobs.length > 0 && (
        <ul className="rows" aria-label="Background library jobs">
          {activeJobs.map((j) => (
            <li key={j.id} className="line-row surface sq lit">
              <span className="cell-name">{j.kind === "docs.crawl" ? `Crawling ${j.label}` : `Embedding ${j.label}`}</span>
              <span className="shimmer small">
                {j.total ? `${j.done ?? 0} / ${j.total} ${j.unit ?? ""}` : "Running"}
              </span>
            </li>
          ))}
        </ul>
      )}

      {projects.filter((p) => p.consent !== "pending").length > 0 && (
        <ul className="rows" aria-label="Project auto-docs settings">
          {projects
            .filter((p) => p.consent !== "pending")
            .map((p) => {
              const pq = Number(p.last_run?.quarantined ?? 0);
              return (
                <li key={p.root} className="line-row surface sq lit">
                  <span className="cell-name">{p.name}</span>
                  <span className="cell-dim mono">{clip(p.root, 36)}</span>
                  <span className={`state-dot${p.consent === "yes" ? "" : " idle"}`}>
                    {autoDocsConsentLabel(p.consent)}
                  </span>
                  {pq > 0 && <span className="state-dot warn">{num(pq)} quarantined</span>}
                  <button
                    type="button"
                    className="btn"
                    disabled={busyProject === p.root || !autoEnabled || (!crawlerEnabled && p.consent !== "yes")}
                    onClick={() => answer(p.root, p.consent !== "yes")}
                  >
                    {p.consent === "yes" ? "Turn off" : "Fetch now"}
                  </button>
                </li>
              );
            })}
        </ul>
      )}
    </section>
  );
}
