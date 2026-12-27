// Data for the architecture map (CodeMap.jsx, #360): `footnote code-map` output turned into the boxes and links of one
// zoom level, and the impact of a selection. Pure functions, so they are tested without a browser.

const KINDS = { database: "Databases", model: "Model runtimes", network: "Network and APIs", system: "Files and system" };
// `server` and `mcp` packages mean the project is called in, so they sit on the "calls in" side.
const INBOUND = { server: ["Serves HTTP", "HTTP"], mcp: ["Serves MCP", "MCP"] };

const LANG_LABELS = {
  rust: "Rust",
  typescript: "TypeScript",
  javascript: "JavaScript",
  python: "Python",
  java: "Java",
  go: "Go",
};

export const LANG_LAYOUT_KEY = "footnote.codemap.langLayout";
export const LANG_LAYOUT_MODES = [
  { id: "split", label: "Split languages" },
  { id: "unified", label: "Unified" },
];

/** Normalize stored or incoming Code Map language layout preference (`"split"` default for polyglot repos). */
export function normalizeLangLayout(raw) {
  return raw === "unified" ? "unified" : "split";
}

/** Read persisted Code Map language layout preference safely, defaulting to `"split"`. */
export function loadLangLayout(storage = typeof localStorage !== "undefined" ? localStorage : null) {
  try {
    return normalizeLangLayout(storage?.getItem?.(LANG_LAYOUT_KEY));
  } catch {
    return "split";
  }
}

/** Persist normalized Code Map language layout preference and return the saved mode. */
export function saveLangLayout(mode, storage = typeof localStorage !== "undefined" ? localStorage : null) {
  const normalized = normalizeLangLayout(mode);
  try {
    storage?.setItem?.(LANG_LAYOUT_KEY, normalized);
  } catch {
    /* ignore: storage write unavailable */
  }
  return normalized;
}

/** Whether the Code Map should group blocks into per-language swimlanes. */
export function shouldShowSwimlanes(engine, langLayout, languageCount) {
  return Boolean(engine && normalizeLangLayout(langLayout) === "split" && (languageCount ?? 0) > 1);
}

const BRIDGE_KINDS = {
  pyo3: "PyO3 FFI",
  tauri_ipc: "Tauri IPC",
  http_route: "HTTP route",
  sql_table: "SQL table",
};

/** Human-readable display label for a language identifier emitted by `code-map`. */
export function langLabel(id) {
  return LANG_LABELS[id] ?? id ?? "Other";
}

/** Human-readable display label for a static cross-language bridge kind. */
export function bridgeKindLabel(kind) {
  return BRIDGE_KINDS[kind] ?? kind ?? "Bridge";
}

/** Group block nodes by their primary language, ordered by total symbol weight. */
export function languageGroups(nodes) {
  const byLang = new Map();
  for (const n of nodes) {
    if (n.kind !== "block") continue;
    const id = n.language || "other";
    let g = byLang.get(id);
    if (!g) {
      g = { id, label: langLabel(id), blocks: [], symbols: 0 };
      byLang.set(id, g);
    }
    g.blocks.push(n);
    g.symbols += n.stats?.symbols ?? 0;
  }
  return [...byLang.values()].sort(
    (a, b) => b.symbols - a.symbols || b.blocks.length - a.blocks.length || a.id.localeCompare(b.id),
  );
}

/** The names a link uses most, as one line: `state_dir, product_settings, ensure_private_dir +28`. */
export function linkNames(l) {
  const s = (l.symbols ?? []).map((x) => x.name).join(", ");
  return s && l.other_symbols ? `${s} +${l.other_symbols}` : s;
}

const last = (p) => p.split("/").pop();

/** Compute auto-disambiguated display names for a list of module IDs.
 *  Mirrors `crates/code`'s `disambiguate_display_names`: colliding leaf names expand with parent
 *  segments (e.g. `foo/src` and `bar/src` stay `foo/src` and `bar/src`, never bare `"src"`). */
export function disambiguateLabels(names) {
  const unique = [...new Set(names.filter(Boolean))];
  const segs = unique.map((id) => (id === "." ? ["."] : id.split("/").filter(Boolean)));
  const take = segs.map((s) => (s.length ? 1 : 0));
  const labelOf = (i) => {
    const s = segs[i];
    if (!s.length) return ".";
    const n = Math.min(take[i], s.length);
    return s.slice(s.length - n).join("/");
  };
  for (;;) {
    const byLabel = new Map();
    for (let i = 0; i < unique.length; i += 1) {
      const lbl = labelOf(i);
      const list = byLabel.get(lbl);
      if (list) list.push(i); else byLabel.set(lbl, [i]);
    }
    let expanded = false;
    for (const group of byLabel.values()) {
      if (group.length < 2) continue;
      for (const i of group) {
        if (take[i] < segs[i].length) {
          take[i] += 1;
          expanded = true;
        }
      }
    }
    if (!expanded) break;
  }
  return new Map(unique.map((id, i) => [id, labelOf(i)]));
}

const edge = (l) => ({ from: l.from, to: l.to, refs: l.references, label: `${l.references}`, names: linkNames(l) });
const bridgeEdge = (b) => {
  const items = Array.isArray(b.items) ? b.items : [];
  const count = b.count ?? (items.length || 1);
  const head = items.slice(0, 3).join(", ");
  const extra = items.length > 3 ? ` +${items.length - 3}` : "";
  return {
    from: b.from,
    to: b.to,
    bridge: true,
    bridgeKind: b.kind,
    origin: b.origin ?? "static_bridge",
    count,
    label: b.label || bridgeKindLabel(b.kind),
    items,
    evidence: Array.isArray(b.evidence) ? b.evidence : [],
    names: head ? `${head}${extra}` : "",
  };
};

/** Level 1: all non-test blocks with symbols (even when they have zero intra-language symbol links), what calls in, and
 *  what they call out to, grouped by kind. Test, benchmark, example, and fixture blocks are listed in `hidden` when product blocks exist. */
export function engineLevel(map) {
  // Tests, benchmarks, examples, and auxiliary skills call the product or sit outside runtime architecture: listed in `hidden` when product blocks exist.
  const aside = (n) => /^(tests?|benches|bench|examples?|e2e|fixtures|skills|agent-skills)(\/|$)/.test(n);
  const links = map.links ?? [];
  const outside = map.outside ?? [];
  const real = (map.blocks ?? []).filter((b) => b.symbols > 0);
  const product = real.filter((b) => !aside(b.name));
  const shown = product.length ? product : real;
  const ids = new Set(shown.map((b) => b.name));
  // One pass over `outside`: the packages each block uses (first three, in order) and, per kind, the deduped package rows.
  const badgesOf = new Map();
  const rows = new Map();
  const seenPkg = new Set();
  for (const o of outside) {
    const key = `${o.class}\u0000${o.package}`;
    const first = !seenPkg.has(key);
    seenPkg.add(key);
    // One row per package, even when two versions of it are in the lock file: only the first of them can be a row.
    if (first && o.used_by.some((u) => ids.has(u))) {
      const list = rows.get(o.class);
      if (list) list.push(o); else rows.set(o.class, [o]);
    }
    if (o.class && !INBOUND[o.class] && o.class !== "standard library") {
      for (const u of new Set(o.used_by)) {
        const list = badgesOf.get(u);
        if (!list) badgesOf.set(u, [o.package]);
        else if (list.length < 3) list.push(o.package);
      }
    }
  }
  const pkgs = (b) => badgesOf.get(b) ?? [];
  const labels = disambiguateLabels(shown.map((b) => b.name));
  const nodes = shown.map((b) => ({
    id: b.name, kind: "block", title: b.display_name || labels.get(b.name) || last(b.name), path: b.name, desc: b.description ?? null, descSource: b.described_in ?? null,
    stats: { files: b.files, symbols: b.symbols }, badges: pkgs(b.name), memories: b.memories?.recent ?? [],
    memoryCount: b.memories?.count ?? 0, drill: b.files > 1 && b.name !== "." ? `files:${b.name}` : null,
    language: b.language ?? b.languages?.[0]?.name ?? null,
    languages: Array.isArray(b.languages) ? b.languages : [],
  }));
  const bridges = (map.bridges ?? [])
    .filter((b) => b.from !== b.to && ids.has(b.from) && ids.has(b.to))
    .map(bridgeEdge);
  const edges = [
    ...links.filter((l) => l.from !== l.to && ids.has(l.from) && ids.has(l.to)).map(edge),
    ...bridges,
  ];
  for (const o of outside.filter((x) => INBOUND[x.class])) {
    const users = o.used_by.filter((u) => ids.has(u));
    if (!users.length) continue;
    const id = `in:${o.package}`;
    nodes.unshift({ id, kind: "actor", title: o.package, desc: INBOUND[o.class][0] });
    for (const u of users) edges.push({ from: id, to: u, label: INBOUND[o.class][1], boundary: true });
  }
  for (const [cls, title] of Object.entries(KINDS)) {
    const pk = rows.get(cls);
    if (!pk) continue;
    const id = `out:${cls}`;
    nodes.push({ id, kind: "outside", title, packages: pk.slice(0, 4).map((o) => ({ name: o.package, refs: o.references, version: o.version })) });
    // Users in order of first appearance, each with the names of the packages it uses.
    const users = new Map();
    for (const o of pk) {
      for (const u of o.used_by) {
        if (!ids.has(u)) continue;
        const names = users.get(u);
        if (!names) users.set(u, [o]);
        else if (names[names.length - 1] !== o) names.push(o);
      }
    }
    for (const [u, os] of users) edges.push({ from: u, to: id, outside: true, label: os.map((o) => o.package).join(", ") });
  }
  const languages = languageGroups(nodes.filter((n) => n.kind === "block" && n.language))
    .map((g) => ({ id: g.id, label: g.label, blocks: g.blocks.length, symbols: g.symbols }));
  return { nodes, edges, bridges, languages, hidden: real.filter((b) => !ids.has(b.name)).map((b) => b.name) };
}

/** Level 2: the files of one block (`code-map --block`), each with its leading doc and size. */
export function filesLevel(map, block) {
  const nodes = (map.blocks ?? []).map((b) => ({
    id: b.name, kind: "file", title: b.name.startsWith(block + "/") ? b.name.slice(block.length + 1) : b.name, path: b.name,
    desc: b.description ?? null, descSource: b.description ? "its leading module doc" : null, stats: { lines: b.lines ?? 0 },
    memories: b.memories?.recent ?? [], memoryCount: b.memories?.count ?? 0,
    language: b.language ?? b.languages?.[0]?.name ?? null,
    languages: Array.isArray(b.languages) ? b.languages : [],
  }));
  const fileIds = new Set(nodes.map((n) => n.id));
  const bridges = (map.bridges ?? [])
    .filter((b) => b.from !== b.to && fileIds.has(b.from) && fileIds.has(b.to))
    .map(bridgeEdge);
  return {
    nodes,
    edges: [...(map.links ?? []).filter((l) => l.from !== l.to && fileIds.has(l.from) && fileIds.has(l.to)).map(edge), ...bridges],
    bridges,
    languages: [],
    hidden: [],
  };
}

/** Everything `id` reaches going down links ("down": what it relies on) or up them ("up": what a change to it affects),
 *  at most `hops` links away. */
export function closure(edges, id, dir, hops = Infinity) {
  const adj = adjacency(edges, dir);
  const seen = new Set();
  let frontier = [id];
  for (let h = 0; h < hops && frontier.length; h++) {
    const next = [];
    for (const c of frontier) {
      for (const b of adj.get(c) ?? []) {
        if (b !== id && !seen.has(b)) { seen.add(b); next.push(b); }
      }
    }
    frontier = next;
  }
  return seen;
}

// Neighbour lists per direction, built once per edges array in O(E), so each walk costs O(V + E) instead of O(V * E).
// Lists keep the edge order, so the walk visits nodes in the same order as scanning the edges would.
const ADJACENCY = new WeakMap();
function adjacency(edges, dir) {
  let both = ADJACENCY.get(edges);
  if (!both) {
    both = { up: new Map(), down: new Map() };
    for (const e of edges) {
      for (const [m, a, b] of [[both.up, e.to, e.from], [both.down, e.from, e.to]]) {
        const list = m.get(a);
        if (list) list.push(b); else m.set(a, [b]);
      }
    }
    ADJACENCY.set(edges, both);
  }
  return dir === "up" ? both.up : both.down;
}
