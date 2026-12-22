import { useEffect, useId, useRef, useState } from "react";
import { BookOpen, Cpu, Globe } from "lucide-react";
import { cancelInstall, footnote, footnoteFresh, invalidateCache, mb, num, pollVisible, restartApp } from "./data.js";
import { gpuView, runningWorkers } from "./gpu.js";
import {
  activeIndexJobs,
  corporaDirView,
  corpusName,
  folderIndexing,
  partitionOwnCorpora,
  sameCorpusPath as samePath,
  siteCrawling,
} from "./corpora.js";
import { PathPill, Switch, Tip, clip, toast } from "./ui.jsx";
import { ChooseCorporaDir } from "./ChooseCorporaDir.jsx";
import { ImportCorpus } from "./ImportCorpus.jsx";
import { IndexLocalFolder } from "./IndexLocalFolder.jsx";
import { DocRow } from "./DocRow.jsx";
import { FolderRow } from "./FolderRow.jsx";
import GpuEmbedding from "./GpuEmbedding.jsx";
import AutoDocsPanel from "./AutoDocsPanel.jsx";
import { UNUSED, groupDocs } from "./docGroups.js";
import {
  autoDocsConsentLabel,
  autoDocsOffReason,
  canApprovePending,
  formatLibList,
  passiveDocJobs,
  pendingAutoDocs,
  promptTitle,
  quarantinedSummary,
} from "./autoDocs.js";

const EFFORTS = [
  { id: "low", label: "Low", tip: "Low: 1–2 threads. Keeps CPU load light while you work." },
  { id: "medium", label: "Medium", tip: "Medium: half the physical cores (default). Busy, not hammered." },
  { id: "high", label: "High", tip: "High: every physical core except one Performance core. Fastest." },
];

export function createEffortWriter(write, show, report) {
  let tail = null, persisted, selected, sequence = 0;
  return {
    get sequence() { return sequence; },
    get busy() { return tail !== null; },
    select(next, previous) {
      if (!tail) persisted = selected = previous;
      if (next === selected) return tail;
      selected = next;
      const current = ++sequence;
      show(next);
      const run = async () => {
        try {
          await write(next);
          persisted = next;
        } catch (error) {
          report(error);
          if (current === sequence) { selected = persisted; show(persisted); }
        }
      };
      const pending = tail ? tail.then(run) : run();
      tail = pending;
      pending.then(() => { if (tail === pending) tail = null; });
      return pending;
    },
  };
}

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

export default function Library({ status: parentStatus, refresh, poll = pollVisible }) {
  const [round, setRound] = useState(0);
  const [state, setState] = useState({ loading: true });
  const [busyPath, setBusyPath] = useState(null);
  const [removeError, setRemoveError] = useState(null);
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
  const effortWriter = useRef(null);
  if (!effortWriter.current) effortWriter.current = createEffortWriter(
    (value) => footnote("config", "set", "library.embed_effort", value),
    (value) => setState((s) => ({ ...s, effort: value })),
    (error) => toast(String(error), "warn"),
  );
  const anchor = `--effort-${useId().replace(/[^a-zA-Z0-9_-]/g, "")}`;

  useEffect(() => {
    if (!parentStatus) return;
    setState((s) => (s.status === parentStatus ? s : { ...s, status: parentStatus }));
  }, [parentStatus]);

  useEffect(() => {
    let live = true;
    const effortSequence = effortWriter.current.sequence;
    const effortPending = effortWriter.current.busy;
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
        setState((previous) => ({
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
          effort: !effortPending && effortSequence === effortWriter.current.sequence
            ? String(effortOpt?.value ?? docs.effort ?? "medium") : previous.effort,
          effortLocked: Boolean(effortOpt?.locked),
        }));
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

  const chooseEffort = (next) => {
    if (state.effortLocked) return;
    effortWriter.current.select(next, state.effort);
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
    let live = true;
    const stop = poll(async () => {
      invalidateCache(["corpora", "docs"]);
      const [data, docs, jobsRes] = await Promise.all([
        footnote("corpora"), footnote("docs", "list"), footnote("jobs").catch(() => ({ jobs: [] })),
      ]);
      if (live) setState((s) => ({ ...s, data, docs: docs.docs ?? [], jobs: jobsRes.jobs ?? [] }));
    }, 5000, { nativeVisible: true });
    return () => { live = false; stop(); };
  }, [embedding, poll]);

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
    const stop = poll(
      () => footnote("jobs").then((j) => active && setLiveJobs(j?.jobs ?? []), () => {}),
      900,
      { immediate: true, nativeVisible: true },
    );
    return () => {
      active = false;
      stop();
    };
  }, [watchingIndex, poll]);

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
    setRemoveError(null);
    try {
      await footnote("corpora", "remove", path);
      setRound((r) => r + 1);
      refresh?.(["status"]);
    } catch (e) {
      setRemoveError({ path, message: String(e) });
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
      await footnote(...args);
      toast(`Built the search index for ${what}.`);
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
                  {EFFORTS.map((e, i) => {
                    const hasActive = EFFORTS.some((x) => x.id === state.effort);
                    const active = state.effort === e.id;
                    return (
                      <Tip key={e.id} tip={e.tip}>
                        <button
                          type="button"
                          role="radio"
                          data-effort={e.id}
                          aria-checked={active}
                          tabIndex={active || (!hasActive && i === 0) ? 0 : -1}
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
            {removeError && (
              <div className="copy warn small" role="alert">
                <span>{removeError.message}</span>{" "}
                <button type="button" className="btn" disabled={busyPath !== null}
                  onClick={() => remove(removeError.path)}>Retry</button>{" "}
                <button type="button" className="btn" onClick={() => setRemoveError(null)}>Dismiss</button>
              </div>
            )}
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
                    return (
                      <FolderRow key={c.path} c={c} busy={busyPath === c.path} building={buildingIdx.has(c.path)}
                        crawling={folderIndexing(liveJobs ?? state.jobs, c.path)} onRemove={() => remove(c.path)}
                        onBuild={() => buildIndex(c.path, ["corpora", "reindex", c.path], name)} />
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
