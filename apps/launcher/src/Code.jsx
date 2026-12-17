import { Suspense, lazy, useCallback, useEffect, useRef, useState } from "react";
import { compactNum, DEFAULT_DIFF_IMPACT_DEPTH, footnote, num, readDeadCode, readDiffImpact } from "./data.js";
import { Failed, Select, Tabs, Tip, toast, useRead } from "./ui.jsx";
import { dismissCppProject, formatCppOfferMessage, loadDismissedCppProjects, shouldOfferCppModule } from "./code/cppModuleOffer.js";
import { Boxes, ChevronLeft, ChevronRight, ExternalLink, FileCode2, FolderGit2, GitFork, Waypoints } from "lucide-react";

const CodeMap = lazy(() => import("./CodeMap.jsx"));

export async function defaultOpenSource({ root, path, line }) {
  const reference = line && line > 0 ? `${path}:${line}` : path;
  if (typeof window !== "undefined" && "__TAURI_INTERNALS__" in window) {
    const { invoke } = await import("@tauri-apps/api/core");
    return invoke("open_source_location", { root, path, line: line ?? null });
  }
  return {
    status: "no_editor",
    opened: false,
    fallback_copy: true,
    reference,
    message: "No editor configured; copied reference instead.",
  };
}

export async function openOrCopySource({ root, path, line, openSource = defaultOpenSource, onNotice }) {
  const fallbackRef = line && line > 0 ? `${path}:${line}` : path;
  try {
    const res = await openSource({ root, path, line: line ?? null });
    if (res?.opened) {
      onNotice?.(`Opened ${res.reference || fallbackRef}`);
      return res;
    }
    const refText = res?.reference || fallbackRef;
    navigator?.clipboard?.writeText?.(refText).catch(() => {});
    onNotice?.(`${res?.message || "Could not open file"} — copied ${refText}`);
    return res ?? { opened: false, fallback_copy: true, reference: refText };
  } catch (err) {
    navigator?.clipboard?.writeText?.(fallbackRef).catch(() => {});
    onNotice?.(`${String(err)} — copied ${fallbackRef}`);
    return { opened: false, fallback_copy: true, reference: fallbackRef, message: String(err) };
  }
}

function useExecRead(args, exec = footnote) {
  const [state, setState] = useState(() => (args ? { loading: true } : {}));
  const key = args ? args.join("\u0000") : "";
  useEffect(() => {
    if (!args) {
      setState((prev) => (Object.keys(prev).length === 0 ? prev : {}));
      return;
    }
    let live = true;
    setState({ loading: true });
    Promise.resolve()
      .then(() => exec(...args))
      .then(
        (data) => live && setState({ data }),
        (error) => live && setState({ error: String(error) }),
      );
    return () => {
      live = false;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [key, exec]);
  return state;
}

const sameSymbolTarget = (a, b) =>
  Boolean(a && b) &&
  a.root === b.root &&
  a.file === b.file &&
  Number(a.line ?? 0) === Number(b.line ?? 0) &&
  a.symbol === b.symbol;

// Code, by zoom level (DESIGN.md section 11): the architecture map of a project and its blocks' files (CodeMap.jsx), then
// one symbol's callers and callees.
// Never the whole graph at once.
export default function Code({ projects, status = null, view, go, exec = footnote, openSource = defaultOpenSource, onRefresh }) {
  const graphs = (projects?.projects ?? []).filter((p) => p.code_graph && p.exists);
  const [root, setRoot] = useState(null);
  // With several graphs the screen opens on all of them; one graph opens straight on its map.
  const project = graphs.find((p) => p.path === root) ?? (graphs.length === 1 ? graphs[0] : null);
  const [activeView, setActiveView] = useState(view || "map");
  const [dismissedCppProjects, setDismissedCppProjects] = useState(() => loadDismissedCppProjects());
  const [cppInstalled, setCppInstalled] = useState(false);
  const [cppInstalling, setCppInstalling] = useState(false);
  const [cppInstallError, setCppInstallError] = useState(null);
  const bodyRef = useRef(null);
  const mapSnapshotRef = useRef({ trail: ["engine"], selectedNodeId: null, mapView: null });
  const [restoreSeq, setRestoreSeq] = useState(0);
  const [mapRestore, setMapRestore] = useState(null);
  const [nav, setNav] = useState(() => ({
    entries: [
      {
        root: project?.path ?? null,
        view: view || "map",
        trail: ["engine"],
        selectedNodeId: null,
        mapView: null,
        scrollTop: 0,
        symbolTarget: null,
        symbolSide: "both",
      },
    ],
    index: 0,
  }));

  useEffect(() => {
    setActiveView(view || "map");
  }, [view]);

  useEffect(() => {
    setCppInstallError(null);
  }, [project?.path]);

  const currentEntry = nav.entries[nav.index] ?? nav.entries[0];
  const canBack = nav.index > 0;
  const canForward = nav.index < nav.entries.length - 1;

  const pushHistory = useCallback(
    (patch) => {
      const snap = mapSnapshotRef.current;
      const scrollTop = bodyRef.current?.scrollTop ?? 0;
      setNav((prev) => {
        const cur = prev.entries[prev.index];
        const updatedCur = {
          ...cur,
          root: project?.path ?? cur.root,
          view: activeView,
          trail: snap.trail ?? cur.trail,
          selectedNodeId: snap.selectedNodeId ?? null,
          mapView: snap.mapView ?? cur.mapView,
          scrollTop,
        };
        const nextEntry = {
          ...updatedCur,
          ...patch,
          scrollTop: patch.scrollTop ?? 0,
        };
        const head = [...prev.entries.slice(0, prev.index), updatedCur, nextEntry];
        return { entries: head, index: head.length - 1 };
      });
    },
    [project?.path, activeView],
  );

  const navigateHistory = useCallback(
    (delta) => {
      const snap = mapSnapshotRef.current;
      const scrollTop = bodyRef.current?.scrollTop ?? 0;
      setNav((prev) => {
        const targetIdx = prev.index + delta;
        if (targetIdx < 0 || targetIdx >= prev.entries.length) return prev;
        const cur = prev.entries[prev.index];
        const updatedCur = {
          ...cur,
          root: project?.path ?? cur.root,
          view: activeView,
          trail: snap.trail ?? cur.trail,
          selectedNodeId: snap.selectedNodeId ?? null,
          mapView: snap.mapView ?? cur.mapView,
          scrollTop,
        };
        const entries = prev.entries.map((e, idx) => (idx === prev.index ? updatedCur : e));
        const target = entries[targetIdx];
        if (target.root && target.root !== project?.path) setRoot(target.root);
        setActiveView(target.view || "map");
        go?.(target.view || "map");
        setRestoreSeq((s) => {
          const nextSeq = s + 1;
          setMapRestore({
            seq: nextSeq,
            trail: target.trail ?? ["engine"],
            selectedNodeId: target.selectedNodeId ?? null,
            mapView: target.mapView ?? null,
          });
          return nextSeq;
        });
        requestAnimationFrame(() => {
          if (bodyRef.current) bodyRef.current.scrollTop = target.scrollTop ?? 0;
        });
        return { entries, index: targetIdx };
      });
    },
    [project?.path, activeView, go],
  );

  const goBack = useCallback(() => navigateHistory(-1), [navigateHistory]);
  const goForward = useCallback(() => navigateHistory(1), [navigateHistory]);

  const handleTabChange = (nextView) => {
    setActiveView(nextView);
    go?.(nextView);
    pushHistory({ view: nextView });
  };

  const inspectSymbol = useCallback(
    (target) => {
      if (!target) return;
      const fullTarget = {
        project: target.project ?? project?.name ?? "",
        root: target.root ?? project?.path ?? "",
        file: target.file ?? "",
        line: target.line ?? 1,
        symbol: target.symbol,
      };
      setActiveView("symbol");
      go?.("symbol");
      pushHistory({ view: "symbol", symbolTarget: fullTarget });
    },
    [project?.name, project?.path, go, pushHistory],
  );

  const selectSymbolTarget = useCallback(
    (target) => {
      if (!target || sameSymbolTarget(currentEntry?.symbolTarget, target)) return;
      pushHistory({ view: "symbol", symbolTarget: target });
    },
    [currentEntry?.symbolTarget, pushHistory],
  );

  const changeSymbolSide = useCallback(
    (side) => {
      if (currentEntry?.symbolSide === side) return;
      pushHistory({ view: "symbol", symbolSide: side });
    },
    [currentEntry?.symbolSide, pushHistory],
  );

  if (!projects) return <div className="body"><span className="skel" /></div>;
  if (graphs.length > 1 && !project) return <Graphs graphs={graphs} open={setRoot} />;
  if (!project)
    return (
      <div className="body">
        <p className="empty">
          No code graph yet. In a project folder, run <code>footnote code-index</code>; its map and symbols then show here.
        </p>
      </div>
    );
  const effectiveView = activeView || "map";
  const skippedCppFiles = project?.skipped_cpp_files ?? 0;
  const langCppInstalled = Boolean(status?.products?.code?.language_modules?.lang_cpp) || cppInstalled;
  const offerCpp = shouldOfferCppModule({
    projectPath: project?.path,
    skippedCppFiles,
    langCppInstalled,
    dismissedProjects: dismissedCppProjects,
  });

  const dismissCppOffer = () => {
    if (!project?.path || cppInstalling) return;
    setCppInstallError(null);
    setDismissedCppProjects(dismissCppProject(undefined, project.path));
  };

  const installCppModule = async () => {
    if (cppInstalling) return;
    setCppInstalling(true);
    setCppInstallError(null);
    try {
      await exec("plugins", "install", "lang-cpp", "--yes");
      setCppInstalled(true);
      toast("C++ module installed. Re-index to graph C++ files.");
      onRefresh?.(["status", "plugins"]);
    } catch (err) {
      setCppInstallError(String(err));
    } finally {
      setCppInstalling(false);
    }
  };
  return (
    <div
      className="body"
      ref={bodyRef}
      onKeyDown={(e) => {
        if (e.altKey && !e.ctrlKey && !e.metaKey && !e.target.closest?.("input, select, textarea")) {
          if (e.key === "ArrowLeft" && canBack) {
            e.preventDefault();
            goBack();
          } else if (e.key === "ArrowRight" && canForward) {
            e.preventDefault();
            goForward();
          }
        }
      }}
    >
      <div className="bar">
        {graphs.length > 1 && (
          <button type="button" className="btn back-btn" onClick={() => setRoot(null)}><ChevronLeft size={14} strokeWidth={2} /> All graphs</button>
        )}
        <div className="nav-hist" role="group" aria-label="Navigation history">
          <button
            type="button"
            className="btn"
            onClick={goBack}
            disabled={!canBack}
            aria-label="Back in code navigation"
            title="Back (Alt+Left)"
          >
            <ChevronLeft size={14} strokeWidth={2} aria-hidden="true" /> Back
          </button>
          <button
            type="button"
            className="btn"
            onClick={goForward}
            disabled={!canForward}
            aria-label="Forward in code navigation"
            title="Forward (Alt+Right)"
          >
            Forward <ChevronRight size={14} strokeWidth={2} aria-hidden="true" />
          </button>
        </div>
        {graphs.length > 1 ? (
          <Select value={project.path} options={graphs.map((p) => ({ value: p.path, label: p.name }))} onChange={(nextRoot) => {
            setRoot(nextRoot);
            pushHistory({ root: nextRoot, trail: ["engine"], selectedNodeId: null, mapView: null, symbolTarget: null });
          }}
            label="Project" icon={FolderGit2} />
        ) : (
          <b>{project.name}</b>
        )}
        <Tabs
          value={effectiveView}
          options={[
            ["map", "Architecture"],
            ["io", "Inputs & Outputs"],
            ["layers", "Layers"],
            ["symbol", "Symbol"],
            ["impact", "Current changes"],
            ["dead", "Unused candidates"],
          ]}
          onChange={handleTabChange}
          label="Code view"
        />
      </div>
      {offerCpp && (
        <div className="confirm" role="region" aria-label="Optional C++ module">
          <p>{formatCppOfferMessage(skippedCppFiles)}</p>
          {cppInstallError && <p className="warn small" role="alert">{cppInstallError}</p>}
          <div className="actions">
            <button
              type="button"
              className="btn primary"
              disabled={cppInstalling}
              onClick={installCppModule}
            >
              {cppInstalling ? "Installing C++ module…" : "Install C++ module"}
            </button>
            <button
              type="button"
              className="btn"
              disabled={cppInstalling}
              onClick={dismissCppOffer}
            >
              Not now
            </button>
          </div>
        </div>
      )}
      {effectiveView === "symbol" ? (
        <Symbol
          root={project.path}
          projectName={project.name}
          target={currentEntry?.symbolTarget}
          side={currentEntry?.symbolSide ?? "both"}
          onSelectTarget={selectSymbolTarget}
          onSideChange={changeSymbolSide}
          exec={exec}
          openSource={openSource}
          key={project.path}
        />
      ) : effectiveView === "layers" ? (
        <Layers root={project.path} key={project.path} />
      ) : effectiveView === "impact" ? (
        <DiffImpact root={project.path} projectName={project.name} exec={exec} onInspectSymbol={inspectSymbol} key={project.path} />
      ) : effectiveView === "dead" ? (
        <DeadCandidates root={project.path} exec={exec} key={project.path} />
      ) : (
        <Suspense fallback={<span className="skel big" />}>
          <CodeMap
            root={project.path}
            project={project.name}
            key={project.path}
            exec={exec}
            openSource={openSource}
            restore={mapRestore}
            ioRequested={effectiveView === "io"}
            onSnapshot={(snap) => {
              mapSnapshotRef.current = snap;
            }}
            onNavigate={(snap) => {
              mapSnapshotRef.current = snap;
              pushHistory({
                view: effectiveView,
                trail: snap.trail,
                selectedNodeId: snap.selectedNodeId,
                mapView: snap.mapView,
              });
            }}
            onOpenSymbol={inspectSymbol}
            onIoChange={(open) => {
              if (!open && effectiveView === "io") handleTabChange("map");
            }}
          />
        </Suspense>
      )}
    </div>
  );
}

/** Every registered code graph as a card with its size; a card opens that project's map. */
function Graphs({ graphs, open }) {
  return (
    <div className="body">
      <div className="graph-grid">
        {graphs.map((p, i) => <GraphCard key={p.path} p={p} i={i} open={() => open(p.path)} />)}
      </div>
    </div>
  );
}

// The rim light follows a fine pointer in the card's own coordinates (design-bank "bordure éclairée").
let spotFrame = 0;
let spotTarget = null;
let spotX = 0, spotY = 0;
const spot = (e) => {
  spotTarget = e.currentTarget;
  spotX = e.clientX;
  spotY = e.clientY;
  if (spotFrame) return;
  spotFrame = requestAnimationFrame(() => {
    spotFrame = 0;
    if (!spotTarget?.isConnected) return;
    const r = spotTarget.getBoundingClientRect();
    spotTarget.style.setProperty("--x", `${spotX - r.left}px`);
    spotTarget.style.setProperty("--y", `${spotY - r.top}px`);
  });
};

function GraphCard({ p, i, open }) {
  const { data, error } = useRead(["code-map", "--root", p.path]);
  const blocks = data?.blocks.filter((b) => b.symbols > 0) ?? [];
  const sum = (k) => blocks.reduce((n, b) => n + (b[k] ?? 0), 0);
  const kpis = [
    [Boxes, "blocks", blocks.length],
    [FileCode2, "files", sum("files")],
    [GitFork, "symbols", sum("symbols")],
    [Waypoints, "links", data?.links.length ?? 0],
  ];
  return (
    <button type="button" className="graph-card surface sq" style={{ "--i": i }} onClick={open} onPointerMove={spot}
      aria-label={`Open the code map of ${p.name}`}>
      <span className="gc-head">
        <span className="gc-glyph" aria-hidden="true"><FolderGit2 size={16} strokeWidth={1.9} /></span>
        <span className="gc-id">
          <b>{p.name}</b>
          <span className="path mono" title={p.path}>{p.path}</span>
        </span>
        <ChevronRight className="gc-go" size={16} strokeWidth={2} aria-hidden="true" />
      </span>
      {error ? <span className="warn small">{clipErr(error)}</span> : (
          <span className="gc-kpis">
            {kpis.map(([Icon, label, v]) => {
              const text = data ? compactNum(v) : "–";
              const exact = data ? num(v) : null;
              const valEl = <b>{text}</b>;
              return (
                <span key={label}>
                  {exact && text !== exact ? <Tip tip={`${exact} ${label}`}>{valEl}</Tip> : valEl}
                  <small><Icon size={12} strokeWidth={1.9} aria-hidden="true" />{label}</small>
                </span>
              );
            })}
          </span>
      )}
    </button>
  );
}

const clipErr = (e) => (e === "ENGINE_MISSING" ? "Engine not found" : String(e).slice(0, 80));

// What the project calls out to, grouped by kind (DESIGN.md section 11, blueprint map of 17 Nov 2026). `server` and `mcp`
// packages mean the project is called in, so they sit on the "calls in" side.
const KINDS = [
  ["database", "Databases"],
  ["model", "Model runtimes"],
  ["network", "Network and APIs"],
  ["system", "Files and system"],
];

const short = (n) => n.split("/").pop();

/** Layers (the Strata direction, 17 Nov 2026): the same map read top to bottom. Entry blocks (nothing calls them), base blocks
 *  (they call no other block), features between, then the outside packages by kind. Under each layer, its links down. */
function Layers({ root }) {
  const { data, error, loading } = useRead(["code-map", "--root", root]);
  if (error) return <Failed error={error} />;
  if (loading || !data) return <span className="skel" />;
  const blocks = data.blocks.filter((b) => b.symbols > 0);
  const links = data.links.filter((l) => blocks.some((b) => b.name === l.from) && blocks.some((b) => b.name === l.to));
  const calls = (b) => links.some((l) => l.from === b.name);
  const entry = blocks.filter((b) => b.entry);
  const base = blocks.filter((b) => !b.entry && !calls(b));
  const features = blocks.filter((b) => !entry.includes(b) && !base.includes(b));
  const max = Math.max(1, ...links.map((l) => l.references));
  const strata = [
    ["Entry", "Where a run starts: nothing else in the project calls these.", entry],
    ["Features", "What the project does.", features],
    ["Base", "Shared by everything: calls no other block.", base],
  ].filter(([, , list]) => list.length);
  const down = (list) => links.filter((l) => list.some((b) => b.name === l.from)).sort((a, b) => b.references - a.references);
  const kinds = KINDS.map(([k, label]) => [label, data.outside.filter((o) => o.class === k)]).filter(([, l]) => l.length);
  return (
    <div className="layers">
      {strata.map(([title, note, list]) => (
        <section key={title} className="stratum" aria-label={title}>
          <div><h2 className="title">{title}</h2><p className="dimmed">{note}</p></div>
          <div className="cells">
            {list.map((b) => (
              <div key={b.name} className="cell">
                <b className="mono">{b.name}</b>
                <span className="dimmed">{num(b.symbols)} symbols · {num(b.files)} files</span>
                {b.memories?.count > 0 && <span className="mems">{b.memories.count === 1 ? "1 memory" : `${b.memories.count} memories`}</span>}
              </div>
            ))}
          </div>
          {down(list).length > 0 && (
            <ul className="down">
              {down(list).map((l) => (
                <li key={l.from + l.to} className={l.references / max > 0.5 ? "heavy" : ""}>
                  {short(l.from)} → <b>{short(l.to)}</b> {num(l.references)}
                  <i style={{ width: Math.max(4, 90 * (l.references / max)) }} />
                </li>
              ))}
            </ul>
          )}
        </section>
      ))}
      {kinds.length > 0 && (
        <section className="stratum" aria-label="Outside">
          <div><h2 className="title">Outside</h2><p className="dimmed">Services and runtimes the project calls out to.</p></div>
          <div className="cells">
            {kinds.flatMap(([label, list]) => list.map((o) => (
              <div key={o.package} className="cell">
                <b className="mono">{o.package}</b>
                <span className="dimmed">{label.toLowerCase()} · {num(o.references)} refs · {o.used_by.map(short).join(", ")}</span>
              </div>
            )))}
          </div>
        </section>
      )}
      <p className="dimmed">Read top to bottom: each layer calls the ones below it. The longest bars are the heaviest links.</p>
    </div>
  );
}

function Symbol({
  root,
  projectName,
  target,
  side = "both",
  onSelectTarget,
  onSideChange,
  exec = footnote,
  openSource = defaultOpenSource,
}) {
  const [name, setName] = useState(target?.symbol ?? "");
  const [asked, setAsked] = useState(target?.symbol ?? null);
  const [sourceNotice, setSourceNotice] = useState("");
  const { data, error, loading } = useExecRead(asked && ["code", asked, "--root", root], exec);

  useEffect(() => {
    if (target?.symbol) {
      setName(target.symbol);
      setAsked(target.symbol);
    }
  }, [target?.symbol, target?.file, target?.line]);

  const found = data?.symbols ?? [];
  const matchedIdx = (() => {
    if (!found.length) return 0;
    if (target?.file) {
      const exact = found.findIndex(
        (f) => f.path === target.file && (!target.line || f.lines?.[0] === target.line),
      );
      if (exact >= 0) return exact;
      const byFile = found.findIndex((f) => f.path === target.file);
      if (byFile >= 0) return byFile;
    }
    return 0;
  })();
  const s = found[matchedIdx];
  const symKey = s ? `${root}:${s.path}:${s.lines?.[0] ?? 0}:${s.name}` : "";

  const handleOpenInEditor = () => {
    if (!s) return;
    openOrCopySource({
      root,
      path: s.path,
      line: s.lines?.[0] ?? 1,
      openSource,
      onNotice: setSourceNotice,
    });
  };

  return (
    <div className="split">
      <div className="map">
        <form
          className="ask"
          onSubmit={(e) => {
            e.preventDefault();
            const n = name.trim();
            if (n) {
              setAsked(n);
              onSelectTarget?.({ project: projectName, root, file: "", line: 0, symbol: n });
            }
          }}
        >
          <label htmlFor="sym" className="sr-only">Symbol name</label>
          <input id="sym" className="input mono" placeholder="A function or type, e.g. lookup" value={name}
            onChange={(e) => setName(e.target.value)} autoComplete="off" spellCheck="false" />
          <button className="btn" type="submit" disabled={!name.trim()}>Find</button>
        </form>
        {error ? <Failed error={error} /> : loading ? <span className="skel" /> : !asked ? (
          <p className="dimmed">Type an exact name. Footnote shows where it is defined, who calls it and what it calls.</p>
        ) : !s ? (
          <p className="empty">Nothing named <code>{asked}</code> in this project&apos;s graph.</p>
        ) : (
          <>
            <Tabs value={side} options={SIDES} onChange={(next) => onSideChange?.(next)} label="Which side" />
            {side === "up" ? (
              <Radius s={s} root={root} projectName={projectName} definitionCount={found.length} exec={exec} key={symKey} />
            ) : (
              <Ego s={side === "down" ? { ...s, callers: [] } : s} key={symKey} />
            )}
          </>
        )}
      </div>
      <aside className="panel" aria-label="Symbol details">
        {s && (
          <>
            {found.length > 1 && (
              <span className="dimmed bar">
                {found.length} definitions
                <Select
                  value={matchedIdx}
                  options={found.map((f, k) => ({ value: k, label: `${f.path}:${f.lines[0]}` }))}
                  onChange={(k) => {
                    const picked = found[Number(k)];
                    if (picked) {
                      onSelectTarget?.({
                        project: projectName,
                        root,
                        file: picked.path,
                        line: picked.lines?.[0] ?? 1,
                        symbol: picked.name,
                      });
                    }
                  }}
                  label="Definition"
                />
              </span>
            )}
            <p className="dimmed mono" data-testid="symbol-identity">
              {projectName} · {s.path}:{s.lines[0]} · {s.name}
            </p>
            <h2 className="title mono">{s.name}</h2>
            <p className="mono sig">{s.signature || s.kind}</p>
            <p className="mono dimmed">{s.path}:{s.lines[0]}–{s.lines[1]}</p>
            <div className="cmap-actions">
              <button
                type="button"
                className="btn primary"
                onClick={handleOpenInEditor}
                aria-label={`Open ${s.path} at line ${s.lines?.[0] ?? 1} in editor`}
              >
                <ExternalLink size={13} strokeWidth={2} aria-hidden="true" /> Open in editor
              </button>
            </div>
            {sourceNotice && <p className="cmap-notice" role="status">{sourceNotice}</p>}
            {data.stale?.length > 0 && (
              <p className="warn">Changed since indexing: {data.stale.join(", ")}. Run <code>footnote code-index</code>.</p>
            )}
            <Places
              label={`Called by · ${s.callers.length}`}
              items={s.callers}
              onSelect={(c) =>
                onSelectTarget?.({
                  project: projectName,
                  root,
                  file: c.path,
                  line: c.lines?.[0] ?? 1,
                  symbol: c.name,
                })
              }
            />
            <Places
              label={`Calls · ${s.callees.length} in project`}
              items={s.callees}
              onSelect={(c) =>
                onSelectTarget?.({
                  project: projectName,
                  root,
                  file: c.path,
                  line: c.lines?.[0] ?? 1,
                  symbol: c.name,
                })
              }
            />
          </>
        )}
      </aside>
    </div>
  );
}

function Places({ label, items, onSelect }) {
  return (
    <>
      <h3 className="section">{label}</h3>
      {items.length === 0 ? <p className="dimmed">None.</p> : (
        <ul className="plain">
          {items.map((c) => (
            <li key={`${c.name}:${c.path}:${c.lines?.[0] ?? 0}`}>
              {onSelect ? (
                <button
                  type="button"
                  className="place-btn"
                  onClick={() => onSelect(c)}
                  aria-label={`Inspect ${c.name} at ${c.path}:${c.lines?.[0] ?? 1}`}
                >
                  <span>{c.name}</span>
                  <span className="mono dimmed">{c.path}:{c.lines[0]}</span>
                </button>
              ) : (
                <div className="place">
                  <span>{c.name}</span>
                  <span className="mono dimmed">{c.path}:{c.lines[0]}</span>
                </div>
              )}
            </li>
          ))}
        </ul>
      )}
    </>
  );
}

const SIDES = [["both", "Both sides"], ["up", "Affected if it changes"], ["down", "It relies on"]];

/** The blast radius upstream (#360): callers by level from `code-impact`, the farthest on the left, the symbol on the right.
 *  The index records levels, not which caller calls which, so one arrow joins each pair of columns. */
function Radius({ s, root, projectName, definitionCount = 1, exec = footnote }) {
  const { data, error, loading } = useExecRead(["code-impact", s.name, "--root", root], exec);
  if (error) return <Failed error={error} />;
  if (loading || !data) return <span className="skel" />;
  const levels = [...new Set(data.callers.map((c) => c.level))].sort((a, b) => b - a);
  const ambiguous = definitionCount > 1;
  const ambiguityBanner = ambiguous ? (
    <p className="warn" role="status">
      Name-only impact (ambiguous): {num(definitionCount)} definitions share <code>{s.name}</code>. Results may include callers of other definitions, not exclusively <code>{s.path}:{s.lines?.[0] ?? 1}</code>.
    </p>
  ) : null;
  if (!levels.length) {
    return (
      <>
        {ambiguityBanner}
        <p className="dimmed">Nothing in the project calls <code>{s.name}</code>, so a change stays inside it.</p>
      </>
    );
  }
  const show = 7, cw = 176, gx = 56, rowH = 44, top = 34;
  const cols = [...levels.map((l) => data.callers.filter((c) => c.level === l)), null];
  const tall = Math.max(...cols.map((c) => (c ? Math.min(show, c.length) + (c.length > show ? 1 : 0) : 1)));
  const H = top + tall * rowH + 8, W = cols.length * (cw + gx) - gx;
  const mid = top + (tall * rowH) / 2;
  return (
    <>
      {ambiguityBanner}
      <figure className="ego">
        <svg viewBox={`0 0 ${W} ${H}`} width="100%" style={{ maxWidth: W }} role="img"
          aria-label={`${s.name} (${s.path}:${s.lines?.[0] ?? 1}): ${data.counts.callers} callers over ${levels.length} levels, ${data.counts.tests} tests${ambiguous ? ", name-only across multiple definitions" : ""}`}>
          <defs>
            <marker id="arrow" viewBox="0 0 8 8" refX="7" refY="4" markerWidth="8" markerHeight="8" markerUnits="userSpaceOnUse" orient="auto">
              <path d="M0 0 L8 4 L0 8 z" className="arrowhead" />
            </marker>
          </defs>
          {cols.map((list, i) => {
            const x = i * (cw + gx);
            const items = list ? list.slice(0, show) : [{ name: s.name }];
            const y0 = mid - (Math.min(show, items.length + (list?.length > show ? 1 : 0)) * rowH) / 2;
            return (
              <g key={i}>
                <text x={x} y={14} className="zone-t">{list ? `Level ${levels[i]} · ${list.length}` : "The symbol"}</text>
                {i < cols.length - 1 && <path className="link on" markerEnd="url(#arrow)" d={`M${x + cw + 6} ${mid} L${x + cw + gx - 6} ${mid}`} />}
                {items.map((c, k) => (
                  <g key={c.name + (c.path ?? "") + k} className={list ? "block" : "block on"}>
                    <rect x={x} y={y0 + k * rowH} width={cw} height={36} rx="8" />
                    <text x={x + 12} y={y0 + k * rowH + 23}>{c.name.length > 19 ? c.name.slice(0, 18) + "…" : c.name}
                      <title>{c.path ? `${c.name} · ${c.path}:${c.line}` : `${s.name} · ${s.path}:${s.lines?.[0] ?? 1}`}</title></text>
                  </g>
                ))}
                {list?.length > show && <text x={x + 12} y={y0 + show * rowH + 20} className="link-t">+ {list.length - show} more</text>}
              </g>
            );
          })}
        </svg>
        <figcaption className="dimmed">
          {projectName ? `${projectName} · ` : ""}<code>{s.path}:{s.lines?.[0] ?? 1}</code> · A change to <code>{s.name}</code>{ambiguous ? " (name-only query)" : ""} reaches {num(data.counts.callers)} callers and {num(data.counts.tests)} tests in{" "}
          {num(data.counts.files)} files, up to {data.depth} levels. Arrows point from callers to what they call.
        </figcaption>
      </figure>
    </>
  );
}

/** Callers on the left, the symbol in the middle, callees on the right. */
function Ego({ s }) {
  const W = 760, rowH = 52, show = 8;
  const left = s.callers.slice(0, show), right = s.callees.slice(0, show);
  const H = Math.max(3, left.length, right.length) * rowH + 32;
  const ys = (n) => Array.from({ length: n }, (_, k) => H / 2 + (k - (n - 1) / 2) * rowH);
  const box = (x, y, label, cls, key) => (
    <g key={key} className={cls}>
      <rect x={x} y={y - 18} width="170" height="36" rx="8" />
      <text x={x + 12} y={y + 5}>{label.length > 20 ? label.slice(0, 19) + "…" : label}<title>{label}</title></text>
    </g>
  );
  return (
    <figure className="ego">
      <svg viewBox={`0 0 ${W} ${H}`} width="100%" style={{ maxWidth: W }} role="img"
        aria-label={`${s.name}: ${s.callers.length} callers, ${s.callees.length} callees`}>
        {ys(left.length).map((y, k) => <path key={"l" + k} className="link on" d={`M190 ${y} C260 ${y}, 240 ${H / 2}, 295 ${H / 2}`} />)}
        {ys(right.length).map((y, k) => <path key={"r" + k} className="link on" d={`M465 ${H / 2} C520 ${H / 2}, 500 ${y}, 570 ${y}`} />)}
        {left.map((c, k) => box(20, ys(left.length)[k], c.name, "block", "lb" + k))}
        {box(295, H / 2, s.name, "block on", "me")}
        {right.map((c, k) => box(570, ys(right.length)[k], c.name, "block", "rb" + k))}
      </svg>
      {(s.callers.length > show || s.callees.length > show) && (
        <figcaption className="dimmed">Showing the first {show} on each side; the full lists are on the right.</figcaption>
      )}
    </figure>
  );
}

const DEPTH_OPTIONS = [1, 2, 3, 4, 5].map((d) => ({
  value: d,
  label: `${d} ${d === 1 ? "hop" : "hops"}`,
}));

function useOnDemandRun() {
  const [state, setState] = useState({});
  const reqId = useRef(0);
  useEffect(() => () => { reqId.current += 1; }, []);
  const start = (fn) => {
    const id = ++reqId.current;
    setState({ loading: true });
    Promise.resolve()
      .then(fn)
      .then(
        (data) => { if (reqId.current === id) setState({ data }); },
        (error) => { if (reqId.current === id) setState({ error: String(error) }); },
      );
  };
  return [state, start];
}

function StaleGraphNotice({ data }) {
  const staleFiles = data?.stale ?? [];
  const reparsedNote = data?.graph?.reparsed_note;
  const reparsedCount = data?.graph?.reparsed ?? 0;
  if (!staleFiles.length && !reparsedNote && !reparsedCount) return null;
  return (
    <>
      {staleFiles.length > 0 && (
        <p className="warn" role="status">
          Changed since indexing: {staleFiles.join(", ")}. Run <code>footnote code-index</code>.
        </p>
      )}
      {reparsedNote ? (
        <p className="warn" role="status">{reparsedNote}</p>
      ) : reparsedCount > 0 ? (
        <p className="warn" role="status">
          {num(reparsedCount)} file(s) were re-parsed after edits. Run <code>footnote code-index</code> to refresh the graph.
        </p>
      ) : null}
    </>
  );
}

/** On-demand working-tree diff impact (`code-impact --diff`) without typing a symbol name (#652). */
function DiffImpact({ root, projectName, exec, onInspectSymbol }) {
  const [depth, setDepth] = useState(DEFAULT_DIFF_IMPACT_DEPTH);
  const [state, start] = useOnDemandRun();
  const run = () => start(() => readDiffImpact(root, { depth, exec }));
  const data = state.data;
  const changedFiles = data?.changed_files ?? [];
  const changedSymbols = data?.changed_symbols ?? [];
  const callers = data?.callers ?? [];
  const tests = data?.tests ?? [];
  const files = data?.files ?? [];
  const blocks = data?.blocks ?? [];
  const untracked = data?.untracked_files ?? [];
  const counts = data?.counts ?? {};
  const totalCallers = counts.callers ?? callers.length;
  const totalTests = counts.tests ?? tests.length;
  const truncated = totalCallers > callers.length || totalTests > tests.length;
  const isEmptyDiff =
    data &&
    changedFiles.length === 0 &&
    changedSymbols.length === 0 &&
    files.length === 0 &&
    callers.length === 0 &&
    tests.length === 0 &&
    untracked.length === 0;

  return (
    <div className="map">
      <div className="bar wrap">
        <Select value={depth} options={DEPTH_OPTIONS} onChange={setDepth} label="Traversal depth" />
        <button type="button" className="btn primary" disabled={state.loading} onClick={run}>
          {state.loading ? "Analyzing…" : data ? "Refresh diff impact" : "Analyze current changes"}
        </button>
        {data && (
          <span className="dimmed">
            Traversal limit: {num(data.depth ?? depth)} {Number(data.depth ?? depth) === 1 ? "hop" : "hops"}
            {data.origin ? ` · ${data.origin} graph` : ""}
          </span>
        )}
      </div>

      {state.error ? (
        <Failed error={state.error} />
      ) : state.loading ? (
        <span className="skel" role="status" aria-label="Analyzing current changes" />
      ) : !data ? (
        <p className="dimmed">
          Inspects pending working-tree <code>git diff</code> changes against <code>HEAD</code> without typing a symbol
          name. Runs only when you ask.
        </p>
      ) : (
        <>
          <StaleGraphNotice data={data} />
          {truncated && (
            <p className="warn" role="status">
              Truncated to engine limit: showing {num(callers.length)} of {num(totalCallers)} callers and{" "}
              {num(tests.length)} of {num(totalTests)} tests.
            </p>
          )}
          {isEmptyDiff ? (
            <p className="empty">No pending working-tree changes against <code>HEAD</code>.</p>
          ) : (
            <div className="split">
              <div className="map">
                <section aria-label="Changed symbols">
                  <h3 className="section">Changed symbols · {num(changedSymbols.length)}</h3>
                  {changedSymbols.length === 0 ? (
                    <p className="dimmed">No indexed symbols inside the changed hunks.</p>
                  ) : (
                    <ul className="plain">
                      {changedSymbols.map((s) => (
                        <li key={`${s.path}:${s.name}:${s.lines?.[0] ?? 0}`}>
                          <button
                            type="button"
                            className="place-btn"
                            onClick={() =>
                              onInspectSymbol?.({
                                project: projectName,
                                root,
                                file: s.path,
                                line: s.lines?.[0] ?? 1,
                                symbol: s.name,
                              })
                            }
                            aria-label={`Inspect ${s.name} at ${s.path}:${s.lines?.[0] ?? 1}`}
                          >
                            <span className="mono">{s.name}</span>
                            <span className="mono dimmed">
                              {s.kind} · {s.path}
                              {s.lines?.length >= 2 ? `:${s.lines[0]}–${s.lines[1]}` : ""}
                            </span>
                          </button>
                        </li>
                      ))}
                    </ul>
                  )}
                </section>

                <section aria-label="Impacted callers">
                  <h3 className="section">Impacted callers · {num(totalCallers)}</h3>
                  {callers.length === 0 ? (
                    <p className="dimmed">No external callers reached within {num(data.depth ?? depth)} hops.</p>
                  ) : (
                    <ul className="plain impact">
                      {callers.map((c) => (
                        <li key={`${c.path}:${c.name}:${c.line}:${c.level}`}>
                          <button
                            type="button"
                            className="place-btn"
                            onClick={() =>
                              onInspectSymbol?.({
                                project: projectName,
                                root,
                                file: c.path,
                                line: c.line ?? 1,
                                symbol: c.name,
                              })
                            }
                            aria-label={`Inspect caller ${c.name} at ${c.path}:${c.line}`}
                          >
                            <span>
                              <span className="lvl">L{c.level}</span>{" "}
                              <span className="mono">{c.name}</span>
                            </span>
                            <span className="mono dimmed">{c.path}:{c.line}</span>
                          </button>
                        </li>
                      ))}
                    </ul>
                  )}
                </section>

                <section aria-label="Impacted tests">
                  <h3 className="section">Impacted tests · {num(totalTests)}</h3>
                  {tests.length === 0 ? (
                    <p className="dimmed">No tests reached within {num(data.depth ?? depth)} hops.</p>
                  ) : (
                    <ul className="plain impact">
                      {tests.map((t) => (
                        <li key={`${t.path}:${t.name}:${t.line}:${t.level}`}>
                          <button
                            type="button"
                            className="place-btn"
                            onClick={() =>
                              onInspectSymbol?.({
                                project: projectName,
                                root,
                                file: t.path,
                                line: t.line ?? 1,
                                symbol: t.name,
                              })
                            }
                            aria-label={`Inspect test ${t.name} at ${t.path}:${t.line}`}
                          >
                            <span>
                              <span className="lvl">L{t.level}</span>{" "}
                              <span className="mono">{t.name}</span>
                            </span>
                            <span className="mono dimmed">{t.path}:{t.line}</span>
                          </button>
                        </li>
                      ))}
                    </ul>
                  )}
                </section>
              </div>

              <aside className="panel">
                <h2 className="title">Impact summary</h2>
                <p className="dimmed">
                  {num(counts.changed_files ?? changedFiles.length)} changed · {num(counts.files ?? files.length)} impacted files ·{" "}
                  {num(totalCallers)} callers · {num(totalTests)} tests
                </p>
                <h3 className="section">Impacted files · {num(files.length)}</h3>
                {files.length === 0 ? (
                  <p className="dimmed">None.</p>
                ) : (
                  <ul className="plain">
                    {files.map((f) => (
                      <li key={f}><span className="mono">{f}</span></li>
                    ))}
                  </ul>
                )}
                {changedFiles.length > 0 && (
                  <>
                    <h3 className="section">Changed files · {num(changedFiles.length)}</h3>
                    <ul className="plain">
                      {changedFiles.map((f) => (
                        <li key={f.path ?? f}><span className="mono">{f.path ?? f}</span></li>
                      ))}
                    </ul>
                  </>
                )}
                {blocks.length > 0 && (
                  <>
                    <h3 className="section">Impacted blocks · {num(blocks.length)}</h3>
                    <ul className="plain">
                      {blocks.map((b) => (
                        <li key={b}><span className="mono">{b}</span></li>
                      ))}
                    </ul>
                  </>
                )}
                {untracked.length > 0 && (
                  <>
                    <h3 className="section">Untracked files · {num(untracked.length)}</h3>
                    <ul className="plain">
                      {untracked.map((u) => (
                        <li key={u}><span className="mono">{u}</span></li>
                      ))}
                    </ul>
                  </>
                )}
              </aside>
            </div>
          )}
        </>
      )}
    </div>
  );
}

/** On-demand dead-code candidates and unreferenced-program hypotheses (`code-dead`, #652). */
function DeadCandidates({ root, exec }) {
  const [state, start] = useOnDemandRun();
  const run = () => start(() => readDeadCode(root, { exec }));
  const data = state.data;
  const programs = data?.programs ?? [];
  const unreferenced = data?.unreferenced_programs ?? [];
  const totalPrograms = data?.total_programs ?? programs.length;
  const totalLabels = data?.total_labels ?? 0;
  const totalDead = data?.total_dead_candidates ?? 0;
  const programsWithDead = programs.filter((p) => (p.dead_candidates?.length ?? 0) > 0);
  const isEmpty = data && totalPrograms === 0 && programs.length === 0 && unreferenced.length === 0;

  return (
    <div className="map">
      <div className="bar wrap">
        <button type="button" className="btn primary" disabled={state.loading} onClick={run}>
          {state.loading ? "Scanning…" : data ? "Rescan unused candidates" : "Scan unused candidates"}
        </button>
        {data && (
          <span className="dimmed">
            {num(totalPrograms)} programs · {num(totalLabels)} labels · {num(totalDead)} unreachable label candidates ·{" "}
            {num(unreferenced.length)} unreferenced in these sources
          </span>
        )}
      </div>

      {state.error ? (
        <Failed error={state.error} />
      ) : state.loading ? (
        <span className="skel" role="status" aria-label="Scanning unused candidates" />
      ) : !data ? (
        <p className="dimmed">
          Scans indexed programs for unreachable labels and programs with no callers in these sources. Results are
          static-analysis hypotheses, not guaranteed dead code. Runs only when you ask.
        </p>
      ) : (
        <>
          <StaleGraphNotice data={data} />
          <p className="dimmed">
            Programs marked <b>unreferenced in these sources</b> have no callers in the indexed files. This is a
            static-analysis hypothesis, not guaranteed dead code—external JCL, CICS tables, or dynamic callers may
            still invoke them.
          </p>
          {isEmpty ? (
            <p className="empty">No indexed COBOL programs found in this project.</p>
          ) : (
            <div className="split">
              <div className="map">
                <section aria-label="Unreachable label candidates">
                  <h3 className="section">Unreachable label candidates · {num(totalDead)}</h3>
                  {programsWithDead.length === 0 ? (
                    <p className="dimmed">No unreachable paragraphs or sections found in the indexed programs.</p>
                  ) : (
                    programsWithDead.map((p) => (
                      <div key={`${p.program}:${p.path}:${p.line}`} className="panel">
                        <div className="bar wrap">
                          <b className="mono">{p.program}</b>
                          <span className="mono dimmed">{p.path}:{p.line}</span>
                          <span className="dimmed">
                            {p.status_label || (p.callers_count === 0 ? "unreferenced in these sources" : "referenced")}
                          </span>
                        </div>
                        <ul className="plain">
                          {p.dead_candidates.map((d) => (
                            <li key={`${d.name}:${d.line}`}>
                              <span className="mono">{d.name}</span>
                              <span className="mono dimmed">
                                {d.is_section ? "section" : "paragraph"} · {d.line}–{d.end_line}
                              </span>
                            </li>
                          ))}
                        </ul>
                      </div>
                    ))
                  )}
                </section>
              </div>

              <aside className="panel">
                <h2 className="title">Unreferenced in these sources</h2>
                <p className="dimmed">Hypotheses only (zero callers found in indexed workspace).</p>
                {unreferenced.length === 0 ? (
                  <p className="dimmed">None.</p>
                ) : (
                  <ul className="plain">
                    {unreferenced.map((name) => (
                      <li key={name}>
                        <span className="mono">{name}</span>
                        <span className="dimmed">unreferenced in these sources</span>
                      </li>
                    ))}
                  </ul>
                )}
              </aside>
            </div>
          )}
        </>
      )}
    </div>
  );
}
