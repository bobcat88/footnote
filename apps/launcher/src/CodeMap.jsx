import { useCallback, useEffect, useId, useMemo, useRef, useState } from "react";
import {
  ArrowLeftRight,
  Boxes,
  ChevronLeft,
  Database,
  ExternalLink,
  FileCode2,
  FileText,
  KeyRound,
  Layers,
  RefreshCw,
  Route,
  Search,
  SlidersHorizontal,
  Sparkles,
  X,
} from "lucide-react";
import "./codemap.css";
import ELK from "elkjs/lib/elk-api.js";
import ElkWorker from "elkjs/lib/elk-worker.min.js?worker";
import {
  constellationNeighbors,
  layoutConstellation,
  prefersReducedMotion,
} from "./codeMap/coolView.js";
import { openOrCopySource } from "./code/openSource.js";
import { footnote, num } from "./data.js";
import {
  IO_CATEGORIES,
  IO_DIRECTIONS,
  directionLabel,
  filterIoMap,
  nextCategoryId,
  nodeIdForEvidence,
} from "./ioMap.js";
import {
  LANG_LAYOUT_MODES,
  bridgeKindLabel,
  closure,
  engineLevel,
  filesLevel,
  langLabel,
  languageGroups,
  loadLangLayout,
  saveLangLayout,
  shouldShowSwimlanes,
} from "./layout.js";

// The architecture map by zoom level (#360; the mockup of 22 Nov 2026 approved in chat): the project's blocks, then the
// files of one block. ELK lays it out left to right (callers left of what they call) with orthogonal routes. Selecting a
// box lights what a change to it affects (amber) and what it relies on (teal). Drag pans, the wheel zooms, Fit shows all.
// Cards are HTML in foreignObject so they can wrap a description; the SVG around them is built here, not by React, because
// ELK's coordinates arrive after an async layout and every selection restyles every path.

const NS = "http://www.w3.org/2000/svg";
const WIDTH = { block: 248, file: 236, outside: 224, actor: 204 };
const esc = (s) => String(s ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]);
const KIND = { block: "Block", file: "File", outside: "Calls out", actor: "Calls in" };
// Strict allowlist: a kind outside KIND (including `__proto__` or markup) never reaches a class name or a lookup.
const kindOf = (n) => (typeof n?.kind === "string" && Object.hasOwn(KIND, n.kind) ? n.kind : "file");
const statsText = (s) => (!s ? "" : s.lines ? `${num(s.lines)} lines` : `${num(s.files)} files · ${num(s.symbols)} symbols`);
const el = (tag, attrs, parent) => {
  const e = document.createElementNS(NS, tag);
  for (const k in attrs) e.setAttribute(k, attrs[k]);
  parent?.appendChild(e);
  return e;
};

function cardHTML(n, maxLines) {
  const kind = kindOf(n);
  const memCount = Number(n.memoryCount) || 0;
  const mem = memCount ? `<span class="mem" title="${memCount} memories anchored here">${memCount}</span>`
    : n.drill ? `<span class="c-open">open ↗</span>` : "";
  const langs = n.languages?.length ? n.languages : (n.language ? [{ name: n.language }] : []);
  const langShown = langs.slice(0, 2);
  const langExtra = langs.length - langShown.length;
  const langHTML = langShown.length
    ? `<div class="c-langs">${langShown.map((l) => `<span class="c-lang" data-lang="${esc(l.name)}"><i aria-hidden="true"></i>${esc(langLabel(l.name))}</span>`).join("")}${langExtra > 0 ? `<span class="c-lang more">+${langExtra}</span>` : ""}</div>`
    : "";
  return `<div xmlns="http://www.w3.org/1999/xhtml" class="card k-${kind}" data-id="${esc(n.id)}" tabindex="0" role="button"
      aria-pressed="false" aria-label="${esc(n.title)}${n.drill ? ", can open" : ""}">
    <div class="c-top"><span class="eyebrow">${KIND[kind]}</span>${mem}</div>
    <div class="c-title">${esc(n.title)}</div>
    ${n.path && n.path !== n.title ? `<div class="c-path">${esc(n.path)}</div>` : ""}
    ${n.packages ? `<ul class="c-pk">${n.packages.map((p) => `<li><span>${esc(p.name)}</span><span>${esc(num(p.refs))}</span></li>`).join("")}</ul>`
      : n.desc ? `<p class="c-desc">${esc(n.desc)}</p>` : kind === "file" ? `<p class="c-desc none">No module doc yet</p>` : ""}
    ${n.stats ? `<div class="c-meta">${esc(statsText(n.stats))}</div>` : ""}
    ${n.stats?.lines ? `<div class="c-bar"><i style="width:${Math.max(4, Math.round((100 * n.stats.lines) / maxLines))}%"></i></div>` : ""}
    ${langHTML}
    ${n.badges?.length ? `<div class="c-badges">${n.badges.map((b) => `<span>${esc(b)}</span>`).join("")}</div>` : ""}
  </div>`;
}

const zoneOf = (engine, n) => (!engine ? null : n.kind === "actor" ? "in" : n.kind === "outside" ? "out" : "code");
const clipLabel = (s, max = 28) => (!s || s.length <= max ? s : `${s.slice(0, max - 1)}…`);

const canvas = typeof document !== "undefined" ? document.createElement("canvas").getContext("2d") : null;
function textWidth(t) {
  if (!canvas) return t.length * 7;
  canvas.font = "11px 'JetBrains Mono Variable', monospace";
  return Math.ceil(canvas.measureText(t).width);
}

async function layout(L, engine, measure, layoutEngine, langLayout = "split") {
  const maxLines = Math.max(1, ...L.nodes.map((n) => n.stats?.lines ?? 0));
  measure.innerHTML = L.nodes.map((n) => `<div style="width:${WIDTH[kindOf(n)]}px">${cardHTML(n, maxLines)}</div>`).join("");
  const size = {};
  [...measure.children].forEach((e, i) => {
    size[L.nodes[i].id] = { w: WIDTH[kindOf(L.nodes[i])], h: Math.ceil(e.firstElementChild.getBoundingClientRect().height) };
  });
  measure.innerHTML = "";
  const root = { id: "root", children: [], edges: [], layoutOptions: {
    "elk.algorithm": "layered", "elk.direction": "RIGHT", "elk.edgeRouting": "ORTHOGONAL", "elk.hierarchyHandling": "INCLUDE_CHILDREN",
    "elk.layered.spacing.nodeNodeBetweenLayers": "56", "elk.spacing.nodeNode": "26", "elk.layered.spacing.edgeNodeBetweenLayers": "16",
    "elk.spacing.edgeEdge": "11", "elk.spacing.edgeLabel": "4", "elk.layered.nodePlacement.strategy": "BRANDES_KOEPF",
    "elk.layered.considerModelOrder.strategy": "NODES_AND_EDGES", "elk.padding": "[top=24,left=24,bottom=24,right=24]",
    // Files inside a block are dense: bundle parallel links into shared trunks.
    ...(engine ? {} : { "elk.layered.mergeEdges": "true", "elk.spacing.nodeNode": "20" }) } };
  const parent = {}, holder = { root }, containerParent = { root: null }, groupMeta = {};
  const ensureZone = (z, extraOpts = {}) => {
    const gid = `g:${z}`;
    if (!holder[gid]) {
      holder[gid] = { id: gid, children: [], edges: [], layoutOptions: { "elk.padding": "[top=40,left=17,bottom=17,right=17]", ...extraOpts } };
      root.children.push(holder[gid]);
      containerParent[gid] = "root";
    }
    return gid;
  };

  const swimlanes = shouldShowSwimlanes(engine, langLayout, L.languages?.length ?? 0);
  if (swimlanes) {
    const codeGid = ensureZone("code", {
      "elk.spacing.componentComponent": "28",
      "elk.padding": "[top=44,left=18,bottom=18,right=18]",
    });
    for (const grp of languageGroups(L.nodes)) {
      const lgid = `g:lang:${grp.id}`;
      holder[lgid] = {
        id: lgid,
        children: [],
        edges: [],
        layoutOptions: { "elk.padding": "[top=36,left=14,bottom=14,right=14]" },
      };
      groupMeta[lgid] = { kind: "lang", lang: grp.id, label: grp.label, blockCount: grp.blocks.length };
      holder[codeGid].children.push(holder[lgid]);
      containerParent[lgid] = codeGid;
    }
  }

  for (const n of L.nodes) {
    const z = zoneOf(engine, n), child = { id: n.id, width: size[n.id].w, height: size[n.id].h };
    if (!z) { root.children.push(child); parent[n.id] = "root"; continue; }
    if (z === "code" && swimlanes) {
      const lgid = `g:lang:${n.language || "other"}`;
      holder[lgid].children.push(child);
      parent[n.id] = lgid;
      continue;
    }
    const gid = ensureZone(z);
    holder[gid].children.push(child);
    parent[n.id] = gid;
  }

  const lca = (a, b) => {
    const seen = new Set();
    for (let cur = a; cur; cur = containerParent[cur]) seen.add(cur);
    for (let cur = b; cur; cur = containerParent[cur]) if (seen.has(cur)) return cur;
    return "root";
  };

  // One line joins the code zone to "Calls out"; which block uses which package shows on selection.
  if (holder["g:out"] && holder["g:code"]) root.edges.push({ id: "ez", sources: ["g:code"], targets: ["g:out"] });
  const place = {};
  L.edges.forEach((e, i) => {
    if (engine && e.outside) return;
    const c = lca(parent[e.from], parent[e.to]);
    const showLabel = (engine && !e.outside) || e.bridge;
    const lblText = showLabel ? clipLabel(e.label, 28) : "";
    holder[c].edges.push({ id: `e${i}`, sources: [e.from], targets: [e.to],
      labels: lblText ? [{ text: lblText, width: textWidth(lblText) + 14, height: 19 }] : [] });
    place[i] = c;
  });
  const out = await layoutEngine.layout(root);
  const at = { root: { x: 0, y: 0 } }, groups = [], boxes = {}, edgeOut = {};
  const collect = (node, ox, oy) => {
    for (const e of node.edges ?? []) edgeOut[e.id] = e;
    for (const c of node.children ?? []) {
      const ax = ox + c.x, ay = oy + c.y;
      if (c.children) {
        at[c.id] = { x: ax, y: ay };
        groups.push({ ...c, x: ax, y: ay, meta: groupMeta[c.id] ?? null });
        collect(c, ax, ay);
      } else {
        boxes[c.id] = { x: ax, y: ay, w: c.width, h: c.height };
      }
    }
  };
  collect(out, 0, 0);
  return { boxes, groups, edgeOut, at, place, width: out.width, height: out.height, maxLines };
}

function roundPath(pts, r = 9) {
  let d = `M${pts[0].x},${pts[0].y}`;
  for (let i = 1; i < pts.length - 1; i++) {
    const p = pts[i - 1], c = pts[i], n = pts[i + 1], d1 = Math.hypot(c.x - p.x, c.y - p.y), d2 = Math.hypot(n.x - c.x, n.y - c.y);
    if (!d1 || !d2) continue;
    const rr = Math.min(r, d1 / 2, d2 / 2);
    d += ` L${c.x + ((p.x - c.x) * rr) / d1},${c.y + ((p.y - c.y) * rr) / d1} Q${c.x},${c.y} ${c.x + ((n.x - c.x) * rr) / d2},${c.y + ((n.y - c.y) * rr) / d2}`;
  }
  const l = pts[pts.length - 1];
  return `${d} L${l.x},${l.y}`;
}

/** Draw a laid-out level into `vp`; returns the cards and paths that selection restyles. */
function render(vp, L, G, engine, zoneTitle) {
  vp.innerHTML = "";
  const gGroups = el("g", {}, vp), gEdges = el("g", {}, vp), gFlow = el("g", {}, vp), gLabels = el("g", {}, vp), gNodes = el("g", {}, vp);
  const ZONES = { in: ["Calls in", true], code: [zoneTitle, false], out: ["Calls out", true] };
  for (const g of G.groups) {
    if (g.meta?.kind === "lang") {
      const grp = el("g", { class: "grp lang-lane", "data-lang": g.meta.lang }, gGroups);
      el("rect", { x: g.x, y: g.y, width: g.width, height: g.height, rx: 12 }, grp);
      el("circle", { class: "lane-dot", cx: g.x + 15, cy: g.y + 18, r: 4, "aria-hidden": "true" }, grp);
      el("text", { x: g.x + 26, y: g.y + 22 }, grp).textContent =
        `${g.meta.label} · ${g.meta.blockCount} ${g.meta.blockCount === 1 ? "block" : "blocks"}`;
      continue;
    }
    const [title, dashed] = ZONES[g.id.slice(2)];
    const grp = el("g", { class: `grp${dashed ? " dashed" : ""}` }, gGroups);
    el("rect", { x: g.x, y: g.y, width: g.width, height: g.height, rx: 16 }, grp);
    el("text", { x: g.x + 17, y: g.y + 24 }, grp).textContent = title;
  }
  const maxRefs = Math.max(1, ...L.edges.map((e) => e.refs ?? 0));
  const edges = L.edges.map((e, i) => {
    const o = G.edgeOut[`e${i}`], off = G.at[G.place[i]], sec = o?.sections?.[0];
    if (!sec || !off) return null;
    const pts = [sec.startPoint, ...(sec.bendPoints ?? []), sec.endPoint].map((p) => ({ x: p.x + off.x, y: p.y + off.y }));
    const kind = e.bridge ? "bridge" : e.boundary ? "boundary" : e.outside ? "outside" : "base";
    const d = roundPath(pts);
    const width = e.bridge ? (1.8 + Math.min(1.8, 0.4 * Math.sqrt(e.count ?? 1))).toFixed(2)
      : e.refs ? (1.2 + 3.2 * Math.sqrt(e.refs / maxRefs)).toFixed(2) : 1.5;
    const path = el("path", { d, class: `edge ${kind === "base" ? "" : kind}`, "stroke-width": width,
      "marker-end": `url(#cm-${kind})` }, gEdges);
    el("title", {}, path).textContent = e.bridge
      ? `${e.from} ⇄ ${e.to}: ${bridgeKindLabel(e.bridgeKind)}${e.items?.length ? ` (${e.items.join(", ")})` : ""}`
      : `${e.from} → ${e.to}${e.refs ? `: ${num(e.refs)} references` : ""}${e.names ? ` (${e.names})` : ""}`;
    let label = null;
    const lo = o.labels?.[0];
    if (lo) {
      label = el("g", { class: `lbl ${kind}` }, gLabels);
      const x = lo.x + off.x, y = lo.y + off.y;
      el("rect", { x, y, width: lo.width, height: lo.height, rx: 9.5 }, label);
      el("text", { x: x + lo.width / 2, y: y + 13, "text-anchor": "middle" }, label).textContent = lo.text || e.label;
    }
    return { e, kind, d, path, label };
  }).filter(Boolean);
  const ez = G.edgeOut.ez?.sections?.[0];
  if (ez) el("path", { d: roundPath([ez.startPoint, ...(ez.bendPoints ?? []), ez.endPoint]), class: "edge outside", "stroke-width": 1.5, "marker-end": "url(#cm-outside)" }, gEdges);
  const cards = {};
  for (const n of L.nodes) {
    const b = G.boxes[n.id];
    if (!b) continue;
    const fo = el("foreignObject", { x: b.x, y: b.y, width: b.w, height: b.h + 2 }, gNodes);
    fo.innerHTML = cardHTML(n, G.maxLines);
    cards[n.id] = fo.firstElementChild;
  }
  return { cards, edges, flow: gFlow };
}

const IO_ICONS = {
  files: FileText,
  config: SlidersHorizontal,
  env_vars: KeyRound,
  tables: Database,
  routes: Route,
};
const createElk = () => new ELK({ workerFactory: () => new ElkWorker() });

export default function CodeMap({
  root,
  project,
  ioRequested = false,
  onIoChange,
  exec = footnote,
  createLayoutEngine = createElk,
  openSource,
  restore,
  onSnapshot,
  onNavigate,
}) {
  const stage = useRef(null), vp = useRef(null), coolVp = useRef(null), measure = useRef(null);
  const drawn = useRef(null);
  const elkRef = useRef(null);
  const layoutCacheRef = useRef(new WeakMap());
  const view = useRef({ x: 0, y: 0, k: 1 });
  useEffect(() => () => {
    elkRef.current?.terminateWorker?.();
    elkRef.current = null;
  }, []);
  const pendingRestoreRef = useRef(null);
  const lastRestoreSeq = useRef(0);
  const ioPanelId = useId();
  const ioSearchId = useId();
  const [trail, setTrail] = useState(["engine"]);
  const [blocks, setBlocks] = useState(null); // level 1's block count, kept for the level switch on level 2
  const [raw, setRaw] = useState({ loading: true });
  const [level, setLevel] = useState({ loading: true });
  const [sel, setSel] = useState(null);
  const [sourceNotice, setSourceNotice] = useState("");
  const [focusedCite, setFocusedCite] = useState(null);
  const [langLayout, setLangLayout] = useState(() => loadLangLayout());
  const setLangMode = useCallback((mode) => {
    const next = saveLangLayout(mode);
    setLangLayout(next);
  }, []);
  const [coolView, setCoolView] = useState(false);
  const [reducedMotion, setReducedMotion] = useState(() => prefersReducedMotion());
  const [ioOpen, setIoOpen] = useState(Boolean(ioRequested));
  const [ioState, setIoState] = useState({ status: "idle" });
  const [ioReloadSeq, setIoReloadSeq] = useState(0);
  const [ioCat, setIoCat] = useState("all");
  const [ioDir, setIoDir] = useState("all");
  const [ioQuery, setIoQuery] = useState("");
  const [debouncedQuery, setDebouncedQuery] = useState("");
  useEffect(() => {
    const timer = setTimeout(() => setDebouncedQuery(ioQuery), 150);
    return () => clearTimeout(timer);
  }, [ioQuery]);
  const [ioScoped, setIoScoped] = useState(true);
  const [ioNotice, setIoNotice] = useState("");
  const prevRequested = useRef(Boolean(ioRequested));
  const at = trail[trail.length - 1];
  const engine = at === "engine";
  const reduced = reducedMotion;

  useEffect(() => {
    if (typeof window === "undefined" || typeof window.matchMedia !== "function") return;
    const mq = window.matchMedia("(prefers-reduced-motion: reduce)");
    const sync = () => setReducedMotion(Boolean(mq.matches));
    sync();
    mq.addEventListener?.("change", sync);
    return () => mq.removeEventListener?.("change", sync);
  }, []);

  // Sync with the top-level Code tab (`#/code/io` vs `#/code/map`) without auto-running on startup.
  useEffect(() => {
    const req = Boolean(ioRequested);
    if (req !== prevRequested.current) {
      prevRequested.current = req;
      setIoOpen(req);
    }
  }, [ioRequested]);

  // Strictly on-demand load of the Inputs & Outputs map when the split pane is opened (never at startup).
  useEffect(() => {
    if (!ioOpen) return;
    if (ioState.status === "ready" && ioReloadSeq === 0) return;
    let live = true;
    setIoState((prev) => ({ ...prev, status: "loading", error: null }));
    exec("code-map", "--root", root, "--depth", "0")
      .then((data) => live && setIoState({ status: "ready", data }))
      .catch((err) => live && setIoState({ status: "error", error: String(err) }));
    return () => { live = false; };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [ioOpen, root, ioReloadSeq]);

  const toggleIo = () => {
    setIoOpen((open) => {
      const next = !open;
      onIoChange?.(next);
      return next;
    });
  };

  const trailRef = useRef(trail);
  const selRef = useRef(sel);
  const onSnapshotRef = useRef(onSnapshot);
  trailRef.current = trail;
  selRef.current = sel;
  onSnapshotRef.current = onSnapshot;

  const apply = useCallback(() => {
    const { x, y, k } = view.current;
    const tr = `translate(${x},${y}) scale(${k})`;
    vp.current?.setAttribute("transform", tr);
    coolVp.current?.setAttribute("transform", tr);
    if (stage.current) {
      stage.current.style.backgroundSize = `${24 * k}px ${24 * k}px`;
      stage.current.style.backgroundPosition = `${x}px ${y}px`;
    }
    onSnapshotRef.current?.({ trail: trailRef.current, selectedNodeId: selRef.current, mapView: { ...view.current } });
  }, []);
  const constellation = useMemo(
    () => (coolView && level.L ? layoutConstellation(level.L, { reducedMotion }) : null),
    [coolView, level.L, reducedMotion],
  );
  // The whole level, centred below the caption and above the legend.
  const fit = useCallback(() => {
    const G = coolView ? constellation : level.G;
    const s = stage.current;
    if (!G || !s) return;
    const r = s.getBoundingClientRect(), top = 76, bottom = 64;
    const k = Math.min((r.width - 48) / G.width, (r.height - top - bottom) / G.height, 1.1);
    view.current = { k, x: (r.width - G.width * k) / 2, y: top + (r.height - top - bottom - G.height * k) / 2 };
    apply();
  }, [coolView, constellation, level.G, apply]);
  const zoomAt = (f, px, py) => {
    const v = view.current, k = Math.min(2.5, Math.max(0.25, v.k * f)), r = k / v.k;
    view.current = { k, x: px - (px - v.x) * r, y: py - (py - v.y) * r };
    apply();
  };

  // Read the level data on root/navigation changes.
  useEffect(() => {
    let live = true;
    setRaw({ loading: true });
    setLevel((l) => ({ ...l, loading: true }));
    if (!pendingRestoreRef.current) setSel(null);
    const args = engine ? ["code-map", "--root", root] : ["code-map", "--root", root, "--block", at.slice(6)];
    exec(...args)
      .then(async (data) => {
        const L = engine ? engineLevel(data) : filesLevel(data, at.slice(6));
        await document.fonts?.ready;
        if (!live) return;
        setRaw({ data, L });
      })
      .catch((err) => live && setRaw({ error: String(err) }));
    return () => { live = false; };
  }, [root, at, exec]);

  // Restore trail, selection, and pan/zoom view when parent history navigates Back/Forward.
  useEffect(() => {
    if (!restore || restore.seq === lastRestoreSeq.current) return;
    lastRestoreSeq.current = restore.seq;
    const nextTrail = restore.trail?.length ? restore.trail : ["engine"];
    pendingRestoreRef.current = restore;
    setTrail(nextTrail);
    setSel(restore.selectedNodeId ?? null);
    if (restore.mapView) {
      view.current = restore.mapView;
      apply();
    }
  }, [restore, apply]);

  useEffect(() => {
    onSnapshot?.({ trail, selectedNodeId: sel, mapView: { ...view.current } });
  }, [trail, sel, onSnapshot]);

  // Lay out and draw whenever level data or language swimlane grouping changes.
  useEffect(() => {
    if (raw.loading) return;
    if (raw.error) {
      setLevel({ error: raw.error });
      return;
    }
    let live = true;
    if (coolView) {
      setLevel({ L: raw.L, G: null, data: raw.data });
      return () => { live = false; };
    }
    const byMode = layoutCacheRef.current.get(raw.L);
    const cachedG = byMode?.get(langLayout);
    if (cachedG) {
      drawn.current = render(vp.current, raw.L, cachedG, engine, project);
      setLevel({ L: raw.L, G: cachedG, data: raw.data });
      if (engine) setBlocks(raw.L.nodes.filter((n) => n.kind === "block").length);
      return () => { live = false; };
    }
    if (!elkRef.current) elkRef.current = createLayoutEngine();
    const layoutEngine = elkRef.current;
    let settled = false;
    setLevel((l) => ({ ...l, loading: true }));
    layout(raw.L, engine, measure.current, layoutEngine, langLayout)
      .then((G) => {
        settled = true;
        if (!live) return;
        let modeMap = layoutCacheRef.current.get(raw.L);
        if (!modeMap) {
          modeMap = new Map();
          layoutCacheRef.current.set(raw.L, modeMap);
        }
        modeMap.set(langLayout, G);
        drawn.current = render(vp.current, raw.L, G, engine, project);
        setLevel({ L: raw.L, G, data: raw.data });
        if (engine) setBlocks(raw.L.nodes.filter((n) => n.kind === "block").length);
      })
      .catch((err) => {
        settled = true;
        if (live) setLevel({ error: String(err) });
      });
    return () => {
      live = false;
      if (!settled && elkRef.current === layoutEngine) {
        layoutEngine.terminateWorker?.();
        elkRef.current = null;
      }
    };
  }, [raw, langLayout, project, engine, coolView, createLayoutEngine]);

  useEffect(() => {
    if (!level.G) return;
    const pending = pendingRestoreRef.current;
    if (pending) {
      pendingRestoreRef.current = null;
      if (pending.mapView) {
        view.current = pending.mapView;
        apply();
        return;
      }
    }
    fit();
  }, [level.G, fit, apply]);
  useEffect(() => {
    if (!level.G) return;
    const raf = requestAnimationFrame(() => fit());
    return () => cancelAnimationFrame(raf);
  }, [ioOpen, level.G, fit]);
  useEffect(() => {
    if (!level.G) return;
    const on = () => fit();
    addEventListener("resize", on);
    return () => removeEventListener("resize", on);
  }, [level.G, fit]);

  // Selection: everything that reaches the box (affected if it changes) and everything it reaches (it relies on). Files
  // inside a block form cycles through hub files, so there it stops at direct neighbours.
  const hops = engine ? Infinity : 1;
  const edges = useMemo(() => level.L?.edges ?? [], [level.L]);
  const up = useMemo(() => (sel ? closure(edges, sel, "up", hops) : new Set()), [edges, sel, hops]);
  const down = useMemo(() => (sel ? closure(edges, sel, "down", hops) : new Set()), [edges, sel, hops]);
  useEffect(() => {
    if (!coolView || constellation) {
      const raf = requestAnimationFrame(() => fit());
      return () => cancelAnimationFrame(raf);
    }
  }, [coolView, constellation, fit]);
  useEffect(() => {
    const D = drawn.current;
    if (!D || !level.G) return;
    stage.current?.classList.toggle("quiet", !engine && !sel);
    for (const [id, card] of Object.entries(D.cards)) {
      const st = !sel ? "" : id === sel ? "is-sel" : up.has(id) && down.has(id) ? "is-both" : up.has(id) ? "is-up" : down.has(id) ? "is-down" : "is-dim";
      card.className = card.className.replace(/\s?is-\w+/g, "") + (st ? ` ${st}` : "");
      card.setAttribute("aria-pressed", String(id === sel));
    }
    D.flow.innerHTML = "";
    for (const x of D.edges) {
      const inUp = (v) => v === sel || up.has(v), inDown = (v) => v === sel || down.has(v);
      const hot = !sel ? null : hops === 1 ? (x.e.from === sel ? "down" : x.e.to === sel ? "up" : null)
        : inDown(x.e.from) && inDown(x.e.to) ? "down" : inUp(x.e.from) && inUp(x.e.to) ? "up" : null;
      x.path.classList.remove("up", "down", "dim");
      x.label?.classList.remove("dim", "hot");
      if (sel && !hot) { x.path.classList.add("dim"); x.label?.classList.add("dim"); }
      if (hot) {
        x.path.classList.add(hot);
        x.label?.classList.add("hot");
        x.path.setAttribute("marker-end", `url(#cm-${hot})`);

      } else x.path.setAttribute("marker-end", `url(#cm-${x.kind})`);
    }
  }, [level.G, sel, up, down, engine, hops]);

  const go = (to) => {
    const nextTrail = [...trail, to];
    setTrail(nextTrail);
    onNavigate?.({ trail: nextTrail, selectedNodeId: null, mapView: view.current });
  };
  const upLevel = useCallback(() => {
    setTrail((t) => {
      if (t.length <= 1) return t;
      const next = t.slice(0, -1);
      onNavigate?.({ trail: next, selectedNodeId: null, mapView: view.current });
      return next;
    });
  }, [onNavigate]);
  useEffect(() => {
    const key = (e) => {
      if (e.key !== "Escape" || e.target.closest?.("input, select, textarea, [role='listbox']")) return;
      if (sel) { const id = sel; setSel(null); drawn.current?.cards[id]?.focus({ preventScroll: true }); } else upLevel();
    };
    addEventListener("keydown", key);
    return () => removeEventListener("keydown", key);
  }, [sel, upLevel]);

  // Input: click selects, double-click or Open goes down, drag pans, the wheel zooms.
  const drag = useRef(null);
  const nodeOf = (t) => {
    const c = t.closest?.(".card");
    return c && level.L?.nodes.find((n) => n.id === c.dataset.id);
  };
  useEffect(() => {
    const s = stage.current;
    const wheel = (ev) => {
      ev.preventDefault();
      const r = s.getBoundingClientRect();
      zoomAt(Math.exp(-ev.deltaY * 0.0015), ev.clientX - r.left, ev.clientY - r.top);
    };
    s.addEventListener("wheel", wheel, { passive: false });
    return () => s.removeEventListener("wheel", wheel);
  }, []);
  const center = () => { const r = stage.current.getBoundingClientRect(); return [r.width / 2, r.height / 2]; };

  const L = level.L;
  const node = sel && L?.nodes.find((n) => n.id === sel);
  const activeScopeNode = node && (node.kind === "block" || node.kind === "file") ? node : null;
  const activeScopeId = activeScopeNode && ioScoped ? activeScopeNode.id : null;
  const filteredIo = useMemo(
    () =>
      filterIoMap(ioState.data, {
        category: ioCat,
        direction: ioDir,
        query: debouncedQuery,
        scopeId: activeScopeId,
        engine,
      }),
    [ioState.data, ioCat, ioDir, debouncedQuery, activeScopeId, engine],
  );
  const handleOpenInEditor = (relPath, line = 1) => {
    setIoNotice("");
    return openOrCopySource({
      root,
      path: relPath,
      line,
      ...(openSource ? { openSource } : {}),
      onNotice: setSourceNotice,
    });
  };

  const focusCitation = (ev) => {
    const cite = typeof ev === "string" ? ev : (ev.cite || `${ev.path}:${ev.line}`);
    const evPath = typeof ev === "string" ? ev.replace(/:\d+$/, "") : ev.path;
    const evLine = typeof ev === "string" ? Number(ev.match(/:(\d+)$/)?.[1] ?? 1) : (ev.line ?? 1);
    const targetId = nodeIdForEvidence(evPath, L?.nodes, engine);
    setSourceNotice("");
    setFocusedCite({ path: evPath, line: evLine, cite });
    if (targetId) {
      setSel(targetId);
      drawn.current?.cards[targetId]?.focus({ preventScroll: true });
      setIoNotice(`Highlighted ${targetId} · ${cite}`);
    } else {
      setIoNotice(cite);
    }
    navigator?.clipboard?.writeText?.(cite).catch(() => {});
  };
  const nodeBridges = sel ? (L?.bridges ?? []).filter((b) => b.from === sel || b.to === sel) : [];
  const edgeTo = (id) => edges.find((x) => (x.from === sel && x.to === id) || (x.to === sel && x.from === id));
  const rows = (ids, color) =>
    ids.length === 0 ? <p className="hint">None.</p> : (
      <ul className="rows">
        {ids.map((id) => {
          const n = L.nodes.find((x) => x.id === id), e = edgeTo(id);
          return (
            <li key={id}>
              <button type="button" onClick={() => { setSel(id); drawn.current?.cards[id]?.focus({ preventScroll: true }); }}>
                <span className="d" style={{ background: color }} />
                <span className="n">
                  {n?.path || n?.title || id}
                  {e?.names && <small>{e.names}</small>}
                </span>
                <span className="v">{e ? (e.bridge ? bridgeKindLabel(e.bridgeKind) : e.refs ? `${num(e.refs)} ref${e.refs === 1 ? "" : "s"}` : "direct") : "via"}</span>
              </button>
            </li>
          );
        })}
      </ul>
    );
  const renderBridges = (list) => (
    <ul className="bridge-list">
      {list.map((b, idx) => (
        <li key={`${b.bridgeKind}:${b.from}:${b.to}:${idx}`} className="bridge-item">
          <div className="bridge-top">
            <span className="bridge-route mono">{b.from} → {b.to}</span>
            <span className="bridge-kind">{bridgeKindLabel(b.bridgeKind)}</span>
          </div>
          {b.items?.length > 0 && <div className="bridge-items mono">{b.items.join(", ")}</div>}
          {b.evidence?.length > 0 && (
            <div className="io-cites">
              {b.evidence.map((cite) => (
                <button
                  key={cite}
                  type="button"
                  className="io-cite mono"
                  onClick={() => focusCitation(cite)}
                  aria-label={`Locate ${cite} on map and copy citation`}
                  title={`Highlight on map & copy ${cite}`}
                >
                  {cite}
                </button>
              ))}
            </div>
          )}
        </li>
      ))}
    </ul>
  );
  return (
    <div className="cmap">
      <div className="cmap-bar">
        {!engine && (
          <button type="button" className="back" onClick={() => {
            setTrail(["engine"]);
            onNavigate?.({ trail: ["engine"], selectedNodeId: null, mapView: view.current });
          }}><ChevronLeft size={14} strokeWidth={2} /> All blocks</button>
        )}
        <nav className="crumbs" aria-label="Zoom level">
          {trail.map((t, i) => (
            <span key={t}>
              {i > 0 && <span className="sep" aria-hidden="true">›</span>}
              <button type="button" aria-current={i === trail.length - 1 ? "page" : undefined}
                onClick={() => {
                  if (i < trail.length - 1) {
                    const nextTrail = trail.slice(0, i + 1);
                    setTrail(nextTrail);
                    onNavigate?.({ trail: nextTrail, selectedNodeId: null, mapView: view.current });
                  }
                }}>
                {t === "engine" ? project : t.slice(6)}
              </button>
            </span>
          ))}
        </nav>
        <div className="levels" role="group" aria-label="Level">
          <button
            type="button"
            className={engine ? "on" : ""}
            aria-pressed={engine}
            onClick={() => {
              if (!engine) {
                setTrail(["engine"]);
                onNavigate?.({ trail: ["engine"], selectedNodeId: null, mapView: view.current });
              }
            }}
            aria-label={`Blocks${blocks != null ? `, ${blocks}` : ""}`}
          >
            <Boxes size={13} strokeWidth={1.9} aria-hidden="true" />{blocks != null && num(blocks)}
          </button>
          <span className={engine ? "" : "on"} aria-label={engine ? "Files: open a block" : `Files, ${L?.nodes.length ?? 0}`}>
            <FileCode2 size={13} strokeWidth={1.9} aria-hidden="true" />{!engine && L && num(L.nodes.length)}
          </span>
        </div>
        {engine && (L?.languages?.length ?? 0) > 1 && (
          <div className="cmap-lang-switch" role="group" aria-label="Language layout">
            <Layers size={13} strokeWidth={1.9} className="cmap-lang-ic" aria-hidden="true" />
            {LANG_LAYOUT_MODES.map((m) => (
              <button
                key={m.id}
                type="button"
                className={langLayout === m.id ? "on" : ""}
                aria-pressed={langLayout === m.id}
                onClick={() => setLangMode(m.id)}
              >
                {m.label}
              </button>
            ))}
          </div>
        )}
        <button
          type="button"
          className={`cmap-cool-toggle${coolView ? " on" : ""}`}
          aria-pressed={coolView}
          onClick={() => setCoolView((v) => !v)}
          title="Toggle whole-graph constellation view"
        >
          <Sparkles size={13} strokeWidth={1.9} aria-hidden="true" />
          <span>Constellation</span>
        </button>
        <button
          type="button"
          className={`cmap-io-toggle${ioOpen ? " on" : ""}`}
          aria-pressed={ioOpen}
          aria-controls={ioPanelId}
          onClick={toggleIo}
        >
          <ArrowLeftRight size={13} strokeWidth={1.9} aria-hidden="true" />
          <span>Inputs &amp; Outputs</span>
        </button>
      </div>
      <div className={`cmap-main${ioOpen ? " io-open" : ""}`}>
        <div className="stage" ref={stage} aria-label={engine ? "Architecture map" : `Files of ${at.slice(6)}`} role="group"
          onPointerDown={(ev) => {
            if (ev.target.closest(".card, .zoom, .cm-c-node")) return;
            drag.current = { x: ev.clientX, y: ev.clientY, vx: view.current.x, vy: view.current.y, moved: false };
            ev.currentTarget.setPointerCapture(ev.pointerId);
          }}
          onPointerMove={(ev) => {
            const d = drag.current;
            if (!d) return;
            const dx = ev.clientX - d.x, dy = ev.clientY - d.y;
            if (!d.moved && Math.hypot(dx, dy) < 4) return;
            d.moved = true;
            stage.current.classList.add("panning");
            view.current = { ...view.current, x: d.vx + dx, y: d.vy + dy };
            apply();
          }}
          onPointerUp={() => { if (drag.current && !drag.current.moved) setSel(null); drag.current = null; stage.current.classList.remove("panning"); }}
          onClick={(ev) => { const n = nodeOf(ev.target); if (n) setSel(n.id); }}
          onDoubleClick={(ev) => { const n = nodeOf(ev.target); if (n?.drill) go(n.drill); }}
          onKeyDown={(ev) => {
            const n = nodeOf(ev.target);
            if (!n || (ev.key !== "Enter" && ev.key !== " ")) return;
            ev.preventDefault();
            if (sel === n.id && n.drill && ev.key === "Enter") go(n.drill); else setSel(n.id);
          }}>
          {!coolView && <svg xmlns={NS}>
            <defs>
              {["base", "boundary", "outside", "bridge", "up", "down"].map((id) => (
                <marker key={id} id={`cm-${id}`} viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" markerUnits="userSpaceOnUse" orient="auto-start-reverse">
                  <path d="M0,1 L9,5 L0,9 z" className={`mk-${id}`} />
                </marker>
              ))}
            </defs>
            <g ref={vp} className={level.loading && !reduced ? "swap" : ""} />
          </svg>}
          {coolView && constellation && <Constellation constellation={constellation} edges={edges} sel={sel} setSel={setSel} go={go} coolVp={coolVp} reducedMotion={reducedMotion} />}
          <div className="overlay caption">
            <b>{engine ? project : at.slice(6)}</b>
            <span>
              {coolView
                ? "Whole-graph constellation: hover a node to trace neighbors, click to inspect."
                : engine
                  ? "Left to right: who calls whom. Line width is the number of code references."
                  : "Files of this block, linked by the code they use from each other. Select one to see its direct links."}
            </span>
          </div>
          <div className="overlay legend">
            <span><i className="ln" />code reference, width = count</span>
            {engine && <span><i className="ln b" />serves a protocol</span>}
            {engine && <span><i className="ln o" />calls out</span>}
            {L?.bridges?.length > 0 && <span><i className="ln br" />cross-language bridge</span>}
            <span><i className="dot up" />affected if it changes</span>
            <span><i className="dot down" />it relies on</span>
          </div>
          <div className="overlay zoom">
            <button type="button" aria-label="Zoom out" onClick={() => zoomAt(1 / 1.2, ...center())}>−</button>
            <button type="button" aria-label="Zoom in" onClick={() => zoomAt(1.2, ...center())}>+</button>
            <button type="button" onClick={fit}>Fit</button>
          </div>
          {level.loading && <div className="overlay loading">Laying out…</div>}
          {level.error && <div className="overlay loading warn" role="alert">{level.error === "ENGINE_MISSING" ? "The Footnote engine was not found." : level.error}</div>}
        </div>
        <aside
          id={ioPanelId}
          className={`cmap-panel${ioOpen ? " io-pane" : ""}`}
          aria-label={ioOpen ? "Inputs and outputs map" : "Details"}
          aria-busy={ioOpen && ioState.status === "loading" ? true : undefined}
        >
          {ioOpen ? (
            <IoSplitPane
              project={project}
              ioState={ioState}
              filtered={filteredIo}
              category={ioCat}
              setCategory={setIoCat}
              direction={ioDir}
              setDirection={setIoDir}
              query={ioQuery}
              setQuery={setIoQuery}
              searchId={ioSearchId}
              activeScopeNode={activeScopeNode}
              ioScoped={ioScoped}
              setIoScoped={setIoScoped}
              focusedCite={focusedCite}
              onOpenCite={(citeObj) => handleOpenInEditor(citeObj.path, citeObj.line)}
              notice={sourceNotice || ioNotice}
              onCite={focusCitation}
              onRefresh={() => setIoReloadSeq((n) => n + 1)}
              onClose={toggleIo}
            />
          ) : !L ? null : !node ? (
            <>
              <span className="eyebrow">{engine ? "Level 1 · blocks" : "Level 2 · files"}</span>
              <h2>{engine ? project : at.slice(6)}</h2>
              {engine ? (
                <>
                  <p>{L.nodes.filter((n) => n.kind === "block").length} blocks of code and what they call out to.</p>
                  {L.languages?.length > 0 && (
                    <div className="c-langs panel-langs">
                      {L.languages.map((lg) => (
                        <span key={lg.id} className="c-lang" data-lang={lg.id}>
                          <i aria-hidden="true" />
                          {lg.label} · {num(lg.blocks)}
                        </span>
                      ))}
                    </div>
                  )}
                  {L.hidden.length > 0 && (
                    <p className="hint">{L.hidden.length} test, skill, or auxiliary block{L.hidden.length === 1 ? "" : "s"} left off the main map: {L.hidden.slice(0, 12).map((h) => <span key={h} className="chip">{h}</span>)}{L.hidden.length > 12 ? " …" : ""}</p>
                  )}
                  {L.bridges?.length > 0 && (
                    <>
                      <h3>Cross-language bridges · {L.bridges.length}</h3>
                      {renderBridges(L.bridges)}
                    </>
                  )}
                </>
              ) : (
                <p>{L.nodes.length} files of <code>{at.slice(6)}</code>. {L.nodes.filter((n) => !n.desc).length} have no module doc yet.</p>
              )}
              <h3>Try</h3>
              <p className="hint">Select a box to light up what it reaches. Double-click a box marked <span className="c-open">open ↗</span>, or use its Open button, to go one level down. Esc goes back up.</p>
            </>
          ) : (
            <>
              <span className="eyebrow">{KIND[node.kind]}</span>
              <h2>{node.title}</h2>
              {node.path && node.path !== node.title && <div className="path">{node.path}</div>}
              {node.languages?.length > 0 && (
                <div className="c-langs panel-langs">
                  {node.languages.map((lg) => (
                    <span
                      key={lg.name}
                      className="c-lang"
                      data-lang={lg.name}
                      title={`${langLabel(lg.name)}: ${num(lg.files)} files, ${num(lg.symbols)} symbols`}
                    >
                      <i aria-hidden="true" />
                      {langLabel(lg.name)}
                      {lg.symbols ? ` · ${num(lg.symbols)}` : ""}
                    </span>
                  ))}
                </div>
              )}
              {node.desc ? (
                <>
                  <p>{node.desc}</p>
                  {node.descSource && <div className="src">from <code>{node.descSource}</code></div>}
                </>
              ) : node.kind === "file" ? (
                <p className="hint">No module doc. A one-line doc at the top of the file would describe this box without any model.</p>
              ) : null}
              {node.stats && (
                <div className="stats">{Object.entries(node.stats).map(([k, v]) => <div key={k}>{num(v)}<small>{k}</small></div>)}</div>
              )}
              {node.drill && <button type="button" className="primary" onClick={() => go(node.drill)}>Open its files ↗</button>}
              {node.kind === "file" && node.path && (
                <div className="cmap-actions">
                  <button
                    type="button"
                    className="btn primary"
                    onClick={() => handleOpenInEditor(node.path, 1)}
                    aria-label={`Open ${node.path} in editor`}
                  >
                    <ExternalLink size={13} strokeWidth={2} aria-hidden="true" /> Open in editor
                  </button>
                </div>
              )}
              {sourceNotice && <p className="cmap-notice" role="status">{sourceNotice}</p>}
              {node.memories?.length > 0 && (
                <>
                  <h3>Memories anchored here · {node.memoryCount}</h3>
                  {node.memories.map((m) => (
                    <div key={m.id} className="memo"><b>#{m.id} · {m.kind} · {m.observed_at}</b><span>{m.text}</span></div>
                  ))}
                </>
              )}
              {node.packages && (
                <>
                  <h3>Packages</h3>
                  <ul className="rows">
                    {node.packages.map((k) => (
                      <li key={k.name}><span className="pk"><span className="n">{k.name} <span className="v">{k.version}</span></span><span className="v">{num(k.refs)} refs</span></span></li>
                    ))}
                  </ul>
                </>
              )}
              {nodeBridges.length > 0 && (
                <>
                  <h3>Cross-language bridges · {nodeBridges.length}</h3>
                  {renderBridges(nodeBridges)}
                </>
              )}
              <h3>Affected if it changes · {up.size}</h3>
              {rows([...up], "var(--warn)")}
              <h3>It relies on · {down.size}</h3>
              {rows([...down], "var(--acc)")}
            </>
          )}
        </aside>
      </div>
      <div ref={measure} className="cmap-measure" aria-hidden="true" />
      <div className="sr-only" aria-live="polite">
        {sourceNotice || ioNotice || (node ? `${node.title} selected. ${up.size} affected if it changes, relies on ${down.size}.` : "")}
      </div>
    </div>
  );
}

function Constellation({ constellation, edges, sel, setSel, go, coolVp, reducedMotion }) {
  const [hoveredId, setHoveredId] = useState(null);
  const activeFocusId = hoveredId ?? sel;
  const constellationFocus = useMemo(() => constellationNeighbors(edges, activeFocusId), [edges, activeFocusId]);
  return (
            <svg
              xmlns={NS}
              className={`cmap-constellation${reducedMotion ? " is-static" : ""}`}
              data-reduced-motion={reducedMotion ? "true" : "false"}
              aria-label="Whole-graph constellation view"
            >
              <g ref={coolVp}>
                <g className="cm-c-edges">
                  {constellation.edges.map((edge) => {
                    const hot = constellationFocus?.incidentEdgeIndices.has(edge.idx);
                    const dim = Boolean(activeFocusId && !hot);
                    const cls = `cm-c-edge ${edge.kind}${hot ? " is-hot" : ""}${dim ? " is-dim" : ""}`;
                    return (
                      <path
                        key={`ce-${edge.idx}`}
                        d={edge.d}
                        className={cls}
                        strokeWidth={edge.strokeWidth}
                      />
                    );
                  })}
                </g>
                <g className="cm-c-nodes">
                  {constellation.nodes.map((n) => {
                    const isSel = n.id === sel;
                    const isHover = n.id === hoveredId;
                    const isNeighbor = Boolean(constellationFocus?.neighbors.has(n.id));
                    const isDim = Boolean(activeFocusId && n.id !== activeFocusId && !isNeighbor);
                    const cls = `cm-c-node k-${n.node.kind}${isSel ? " is-sel" : ""}${isHover ? " is-hover" : ""}${isNeighbor ? " is-neighbor" : ""}${isDim ? " is-dim" : ""}`;
                    const orbStyle = {
                      "--node-acc": n.accent,
                      "--drift-x": n.drift.ax,
                      "--drift-y": n.drift.ay,
                      "--drift-dur": `${n.drift.duration}s`,
                      "--drift-delay": `-${n.drift.phase}s`,
                    };
                    return (
                      <g
                        key={n.id}
                        className={cls}
                        data-id={n.id}
                        transform={`translate(${n.x},${n.y})`}
                        tabIndex={0}
                        role="button"
                        aria-pressed={isSel}
                        aria-label={`${n.node.title}${n.node.kind ? `, ${KIND[n.node.kind]}` : ""}`}
                        onMouseEnter={() => setHoveredId(n.id)}
                        onMouseLeave={() => setHoveredId((prev) => (prev === n.id ? null : prev))}
                        onClick={(ev) => {
                          ev.stopPropagation();
                          setSel(n.id);
                        }}
                        onDoubleClick={(ev) => {
                          ev.stopPropagation();
                          if (n.node.drill) go(n.node.drill);
                        }}
                        onKeyDown={(ev) => {
                          if (ev.key !== "Enter" && ev.key !== " ") return;
                          ev.preventDefault();
                          ev.stopPropagation();
                          if (sel === n.id && n.node.drill && ev.key === "Enter") go(n.node.drill);
                          else setSel(n.id);
                        }}
                      >
                        <g className="cm-c-orb" style={orbStyle}>
                          <circle className="cm-c-halo" r={n.r + 7} />
                          <circle className="cm-c-core" r={n.r} />
                          <text className="cm-c-label" y={n.r + 14} textAnchor="middle">
                            {clipLabel(n.node.title, 22)}
                          </text>
                        </g>
                      </g>
                    );
                  })}
                </g>
              </g>
            </svg>
  );
}

function IoSplitPane({
  project,
  ioState,
  filtered,
  category,
  setCategory,
  direction,
  setDirection,
  query,
  setQuery,
  searchId,
  activeScopeNode,
  ioScoped,
  setIoScoped,
  notice,
  focusedCite,
  onOpenCite,
  onCite,
  onRefresh,
  onClose,
}) {
  const tablistRef = useRef(null);
  const ioBaseId = useId();
  const ioTabPanelId = `${ioBaseId}-panel`;
  const ioTabId = (cat) => `${ioBaseId}-tab-${cat}`;
  const onCategoryKeyDown = (e) => {
    const next = nextCategoryId(category, e.key);
    if (!next) return;
    e.preventDefault();
    setCategory(next);
    requestAnimationFrame(() => {
      tablistRef.current?.querySelector(`[data-cat="${next}"]`)?.focus();
    });
  };
  const hasFilters = Boolean(query.trim()) || direction !== "all" || category !== "all";

  return (
    <div className="io-wrap">
      <div className="io-head">
        <div>
          <span className="eyebrow">On-demand I/O map</span>
          <h2>Inputs &amp; Outputs</h2>
        </div>
        <div className="io-head-actions">
          <button
            type="button"
            className="io-ic-btn"
            onClick={onRefresh}
            disabled={ioState.status === "loading"}
            aria-label="Refresh inputs and outputs"
            title="Refresh"
          >
            <RefreshCw size={13} strokeWidth={1.9} className={ioState.status === "loading" ? "spin" : ""} aria-hidden="true" />
          </button>
          <button
            type="button"
            className="io-ic-btn"
            onClick={onClose}
            aria-label="Close inputs and outputs split pane"
            title="Close split pane"
          >
            <X size={14} strokeWidth={1.9} aria-hidden="true" />
          </button>
        </div>
      </div>

      {activeScopeNode && (
        <div className="io-scope" role="group" aria-label="Scope">
          <button
            type="button"
            className={ioScoped ? "on" : ""}
            aria-pressed={ioScoped}
            onClick={() => setIoScoped(true)}
          >
            In <span className="mono">{activeScopeNode.title}</span>
          </button>
          <button
            type="button"
            className={!ioScoped ? "on" : ""}
            aria-pressed={!ioScoped}
            onClick={() => setIoScoped(false)}
          >
            All of {project}
          </button>
        </div>
      )}

      {ioState.status === "loading" ? (
        <div className="io-loading" role="status" aria-label="Scanning inputs and outputs">
          <span className="io-skel w60" />
          <span className="io-skel w90" />
          <span className="io-skel w75" />
          <span className="io-skel w85" />
          <span className="io-skel w50" />
        </div>
      ) : ioState.status === "error" ? (
        <div className="io-error" role="alert">
          <p>{ioState.error === "ENGINE_MISSING" ? "The Footnote engine was not found." : ioState.error}</p>
          <button type="button" className="primary" onClick={onRefresh}>Retry</button>
        </div>
      ) : (
        <>
          <div className="io-controls">
            <div className="io-search">
              <Search size={13} strokeWidth={1.9} aria-hidden="true" className="io-search-ic" />
              <label htmlFor={searchId} className="sr-only">Filter inputs and outputs</label>
              <input
                id={searchId}
                type="search"
                className="io-input mono"
                placeholder="Filter path, env, table, route…"
                value={query}
                onChange={(e) => setQuery(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Escape" && query) {
                    e.stopPropagation();
                    setQuery("");
                  }
                }}
                autoComplete="off"
                spellCheck="false"
              />
              {query && (
                <button type="button" className="io-clear" onClick={() => setQuery("")} aria-label="Clear filter">
                  <X size={12} strokeWidth={2} aria-hidden="true" />
                </button>
              )}
            </div>
            <div className="io-dirs" role="group" aria-label="Direction">
              {IO_DIRECTIONS.map((d) => (
                <button
                  key={d.id}
                  type="button"
                  className={direction === d.id ? "on" : ""}
                  aria-pressed={direction === d.id}
                  onClick={() => setDirection(d.id)}
                >
                  {d.label}
                </button>
              ))}
            </div>
          </div>

          <div
            ref={tablistRef}
            className="io-cats"
            role="tablist"
            aria-label="I/O categories"
            onKeyDown={onCategoryKeyDown}
          >
            <button
              type="button"
              role="tab"
              id={ioTabId("all")}
              data-cat="all"
              aria-selected={category === "all"}
              aria-controls={ioTabPanelId}
              tabIndex={category === "all" ? 0 : -1}
              className={`io-cat${category === "all" ? " on" : ""}`}
              onClick={() => setCategory("all")}
            >
              <span>All</span>
              <span className="io-cnt">{num(filtered.counts.total)}</span>
            </button>
            {IO_CATEGORIES.map((c) => {
              const Icon = IO_ICONS[c.id];
              const selected = category === c.id;
              return (
                <button
                  key={c.id}
                  type="button"
                  role="tab"
                  id={ioTabId(c.id)}
                  data-cat={c.id}
                  aria-selected={selected}
                  aria-controls={ioTabPanelId}
                  tabIndex={selected ? 0 : -1}
                  className={`io-cat${selected ? " on" : ""}`}
                  onClick={() => setCategory(c.id)}
                >
                  <Icon size={12} strokeWidth={1.9} aria-hidden="true" />
                  <span>{c.short}</span>
                  <span className="io-cnt">{num(filtered.counts[c.id])}</span>
                </button>
              );
            })}
          </div>

          <div className="io-meta">
            <span>
              {num(filtered.visibleTotal)} item{filtered.visibleTotal === 1 ? "" : "s"}
              {ioState.data?.files_scanned != null ? ` · ${num(ioState.data.files_scanned)} files scanned` : ""}
              {ioState.data?.truncated ? " · bounded" : ""}
            </span>
            {notice && <span className="io-notice mono">{notice}</span>}
            {focusedCite && onOpenCite && (
              <button
                type="button"
                className="io-cite mono"
                onClick={() => onOpenCite(focusedCite)}
                aria-label={`Open ${focusedCite.cite} in editor`}
              >
                Open in editor
              </button>
            )}
          </div>

          <div
            id={ioTabPanelId}
            role="tabpanel"
            aria-labelledby={ioTabId(category)}
            className={filtered.visibleTotal === 0 ? "io-empty" : "io-sections"}
          >
            {filtered.visibleTotal === 0 ? (
              filtered.unscopedTotal === 0 ? (
                <p className="hint">No static files, config, env vars, tables, or routes were detected in this repository.</p>
              ) : activeScopeNode && ioScoped ? (
                <>
                  <p className="hint">No matching inputs or outputs in <code>{activeScopeNode.title}</code>.</p>
                  <button type="button" className="io-reset" onClick={() => setIoScoped(false)}>
                    Show whole project ({num(filtered.unscopedTotal)})
                  </button>
                </>
              ) : (
                <>
                  <p className="hint">No entries match the current filter.</p>
                  {hasFilters && (
                    <button
                      type="button"
                      className="io-reset"
                      onClick={() => {
                        setCategory("all");
                        setDirection("all");
                        setQuery("");
                      }}
                    >
                      Clear filters
                    </button>
                  )}
                </>
              )
            ) : (
              filtered.sections.map((sec) => {
                if (category === "all" && sec.items.length === 0) return null;
                const Icon = IO_ICONS[sec.id];
                return (
                  <section key={sec.id} className="io-sec" aria-label={sec.label}>
                    <h3 className="io-sec-h">
                      <Icon size={12} strokeWidth={1.9} aria-hidden="true" />
                      <span>{sec.label}</span>
                      <span className="io-cnt">{num(sec.items.length)}</span>
                    </h3>
                    <ul className="io-list">
                      {sec.items.map((item) => (
                        <li key={`${sec.id}:${item.name}`} className="io-item">
                          <div className="io-item-top">
                            <span className="io-name mono" title={item.name}>{item.name}</span>
                            <span className={`io-dir d-${item.direction}`}>{directionLabel(item.direction)}</span>
                          </div>
                          {item.detail && <div className="io-detail">{item.detail}</div>}
                          {item.evidence?.length > 0 && (
                            <div className="io-cites">
                              {item.evidence.map((ev) => {
                                const cite = ev.cite || `${ev.path}:${ev.line}`;
                                return (
                                  <button
                                    key={`${cite}:${ev.direction}`}
                                    type="button"
                                    className="io-cite mono"
                                    onClick={() => onCite(ev)}
                                    aria-label={`Locate ${cite} on map and copy citation`}
                                    title={`Highlight on map & copy ${cite}`}
                                  >
                                    {cite}
                                  </button>
                                );
                              })}
                            </div>
                          )}
                        </li>
                      ))}
                    </ul>
                  </section>
                );
              })
            )}
          </div>
        </>
      )}
    </div>
  );
}
