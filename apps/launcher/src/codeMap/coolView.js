// Pure deterministic whole-graph constellation layout and neighbor-highlight helpers (#15).
// Kept pure and side-effect free so layout, edge routing, and reduced-motion behavior are unit-tested without a DOM.

const TAU = Math.PI * 2;
const GOLDEN_ANGLE = Math.PI * (3 - Math.sqrt(5));

const LANG_TOKEN = {
  rust: "var(--c4)",
  typescript: "var(--c1)",
  javascript: "var(--warn)",
  python: "var(--c2)",
  go: "var(--c3)",
  java: "var(--acc2)",
};

/** Resolve a theme CSS custom property for a constellation node without raw color literals. */
export function nodeAccentToken(node) {
  if (!node) return "var(--acc)";
  if (node.kind === "actor") return "var(--acc2)";
  if (node.kind === "outside") return "var(--mute)";
  if (node.language && LANG_TOKEN[node.language]) return LANG_TOKEN[node.language];
  return "var(--acc)";
}

/** Detect `prefers-reduced-motion: reduce` safely in browser, test, or SSR environments. */
export function prefersReducedMotion(win = typeof window !== "undefined" ? window : undefined) {
  try {
    return Boolean(win?.matchMedia?.("(prefers-reduced-motion: reduce)")?.matches);
  } catch {
    // ignore: matchMedia unavailable in headless/restricted environment
    return false;
  }
}

/** Stable 32-bit FNV-1a hash for deterministic seeding from node IDs. */
function hashString(str) {
  let h = 2166136261;
  const s = String(str ?? "");
  for (let i = 0; i < s.length; i++) {
    h ^= s.charCodeAt(i);
    h = Math.imul(h, 16777619);
  }
  return h >>> 0;
}

/** Compute direct neighbors and incident edge indices for hover/focus highlighting. */
export function constellationNeighbors(edges, nodeId) {
  const neighbors = new Set();
  const up = new Set();
  const down = new Set();
  const incidentEdgeIndices = new Set();

  if (!nodeId || !Array.isArray(edges)) {
    return { selectedId: nodeId ?? null, neighbors, up, down, incidentEdgeIndices };
  }

  edges.forEach((e, idx) => {
    if (!e) return;
    if (e.from === nodeId) {
      incidentEdgeIndices.add(idx);
      if (e.to && e.to !== nodeId) {
        neighbors.add(e.to);
        down.add(e.to);
      }
    }
    if (e.to === nodeId) {
      incidentEdgeIndices.add(idx);
      if (e.from && e.from !== nodeId) {
        neighbors.add(e.from);
        up.add(e.from);
      }
    }
  });

  return { selectedId: nodeId, neighbors, up, down, incidentEdgeIndices };
}

/**
 * Compute a deterministic whole-graph radial + force-relaxed constellation layout.
 * Handles empty, single-node, and multi-node graphs, and zeroes ambient drift when `reducedMotion` is true.
 */
export function layoutConstellation(
  level,
  { width = 960, height = 640, padding = 68, reducedMotion = false } = {},
) {
  const rawNodes = Array.isArray(level?.nodes) ? level.nodes : [];
  const rawEdges = Array.isArray(level?.edges) ? level.edges : [];
  const cx = width / 2;
  const cy = height / 2;

  if (rawNodes.length === 0) {
    return { nodes: [], edges: [], width, height, reducedMotion: Boolean(reducedMotion) };
  }

  // Deterministic ordering by node ID so layout is invariant to input permutation.
  const sorted = [...rawNodes].sort((a, b) => String(a.id).localeCompare(String(b.id)));
  const indexById = new Map(sorted.map((n, i) => [n.id, i]));

  const degree = new Map(sorted.map((n) => [n.id, 0]));
  for (const e of rawEdges) {
    if (!e || !indexById.has(e.from) || !indexById.has(e.to) || e.from === e.to) continue;
    degree.set(e.from, (degree.get(e.from) ?? 0) + 1);
    degree.set(e.to, (degree.get(e.to) ?? 0) + 1);
  }

  const maxDegree = Math.max(1, ...degree.values());
  const maxWeight = Math.max(
    1,
    ...sorted.map((n) => n.stats?.symbols ?? n.stats?.lines ?? 1),
  );

  const usableR = Math.max(40, Math.min(width, height) / 2 - padding);

  if (sorted.length === 1) {
    const only = sorted[0];
    const deg = degree.get(only.id) ?? 0;
    const node = {
      id: only.id,
      node: only,
      x: cx,
      y: cy,
      r: 22,
      degree: deg,
      accent: nodeAccentToken(only),
      drift: reducedMotion
        ? { ax: 0, ay: 0, phase: 0, duration: 0 }
        : { ax: 2.5, ay: 2.0, phase: 0, duration: 7 },
    };
    return { nodes: [node], edges: [], width, height, reducedMotion: Boolean(reducedMotion) };
  }

  // Initial deterministic radial placement: high-degree/hub nodes closer to center, peripheral/outside on outer rings.
  const pos = sorted.map((n, i) => {
    const deg = degree.get(n.id) ?? 0;
    const centrality = deg / maxDegree;
    const kindBias = n.kind === "actor" || n.kind === "outside" ? 0.88 : 0.25 + (1 - centrality) * 0.58;
    const jitter = ((hashString(n.id) % 1000) / 1000 - 0.5) * 0.08;
    const ring = Math.min(0.96, Math.max(0.14, kindBias + jitter));
    const angle = i * GOLDEN_ANGLE + ((hashString(n.id) % 360) * TAU) / 3600;
    const weight = n.stats?.symbols ?? n.stats?.lines ?? 1;
    const r = 10 + Math.round(11 * Math.sqrt(weight / maxWeight)) + Math.min(5, deg);
    return {
      id: n.id,
      node: n,
      x: cx + Math.cos(angle) * usableR * ring,
      y: cy + Math.sin(angle) * usableR * ring,
      r,
      degree: deg,
      accent: nodeAccentToken(n),
    };
  });

  // Fixed-iteration deterministic force relaxation (repulsion + edge springs + gentle centering).
  const validEdges = [];
  rawEdges.forEach((e, idx) => {
    if (!e) return;
    const si = indexById.get(e.from);
    const ti = indexById.get(e.to);
    if (si == null || ti == null || si === ti) return;
    validEdges.push({ e, idx, si, ti });
  });

  const iterations = 56;
  const kIdeal = Math.max(58, Math.sqrt((width * height) / Math.max(2, pos.length)) * 0.72);
  const dispX = new Float64Array(pos.length);
  const dispY = new Float64Array(pos.length);

  for (let iter = 0; iter < iterations; iter++) {
    dispX.fill(0);
    dispY.fill(0);
    const temp = (1 - iter / iterations) * 18 + 1.5;

    // Pairwise repulsion
    for (let i = 0; i < pos.length; i++) {
      for (let j = i + 1; j < pos.length; j++) {
        const dx = pos[i].x - pos[j].x;
        const dy = pos[i].y - pos[j].y;
        const dist = Math.hypot(dx, dy) || 0.01;
        const minDist = pos[i].r + pos[j].r + 22;
        const rep = (kIdeal * kIdeal) / dist + (dist < minDist ? (minDist - dist) * 2.2 : 0);
        const fx = (dx / dist) * rep;
        const fy = (dy / dist) * rep;
        dispX[i] += fx;
        dispY[i] += fy;
        dispX[j] -= fx;
        dispY[j] -= fy;
      }
    }

    // Edge attraction
    for (const { si, ti } of validEdges) {
      const dx = pos[ti].x - pos[si].x;
      const dy = pos[ti].y - pos[si].y;
      const dist = Math.hypot(dx, dy) || 0.01;
      const att = (dist * dist) / (kIdeal * 1.6);
      const fx = (dx / dist) * att;
      const fy = (dy / dist) * att;
      dispX[si] += fx;
      dispY[si] += fy;
      dispX[ti] -= fx;
      dispY[ti] -= fy;
    }

    // Gentle gravity toward center so disconnected components stay framed
    for (let i = 0; i < pos.length; i++) {
      dispX[i] += (cx - pos[i].x) * 0.06;
      dispY[i] += (cy - pos[i].y) * 0.06;

      const d = Math.hypot(dispX[i], dispY[i]) || 1;
      const step = Math.min(d, temp);
      pos[i].x = Math.min(width - padding, Math.max(padding, pos[i].x + (dispX[i] / d) * step));
      pos[i].y = Math.min(height - padding, Math.max(padding, pos[i].y + (dispY[i] / d) * step));
    }
  }

  // Round coordinates & attach deterministic ambient drift metadata.
  const nodes = pos.map((p) => {
    const h = hashString(p.id);
    const drift = reducedMotion
      ? { ax: 0, ay: 0, phase: 0, duration: 0 }
      : {
          ax: Number((1.8 + (h % 24) / 10).toFixed(2)),
          ay: Number((1.6 + ((h >>> 5) % 22) / 10).toFixed(2)),
          phase: Number((((h >>> 10) % 628) / 100).toFixed(2)),
          duration: Number((6.5 + ((h >>> 16) % 45) / 10).toFixed(2)),
        };
    return {
      ...p,
      x: Number(p.x.toFixed(2)),
      y: Number(p.y.toFixed(2)),
      drift,
    };
  });

  const maxRefs = Math.max(1, ...validEdges.map(({ e }) => e.refs ?? e.count ?? 1));
  const edges = validEdges.map(({ e, idx, si, ti }) => {
    const a = nodes[si];
    const b = nodes[ti];
    const mx = (a.x + b.x) / 2;
    const my = (a.y + b.y) / 2;
    const dx = b.x - a.x;
    const dy = b.y - a.y;
    const len = Math.hypot(dx, dy) || 1;
    // Slight deterministic arc perpendicular to the chord so reciprocal/parallel edges remain legible.
    const bend = Math.min(28, len * 0.12) * (idx % 2 === 0 ? 1 : -1);
    const qx = Number((mx + (-dy / len) * bend).toFixed(2));
    const qy = Number((my + (dx / len) * bend).toFixed(2));
    const kind = e.bridge ? "bridge" : e.boundary ? "boundary" : e.outside ? "outside" : "base";
    const weight = e.refs ?? e.count ?? 1;
    const strokeWidth = Number((1.1 + 2.4 * Math.sqrt(weight / maxRefs)).toFixed(2));
    return {
      idx,
      edge: e,
      from: a.id,
      to: b.id,
      kind,
      strokeWidth,
      d: `M${a.x},${a.y} Q${qx},${qy} ${b.x},${b.y}`,
    };
  });

  return { nodes, edges, width, height, reducedMotion: Boolean(reducedMotion) };
}
