/**
 * Zero-dependency loader and flat typed-array wrapper for `sugiyama_wasm.wasm`.
 * Enforces zero WASM host imports and optional TOCTOU-free SHA-256 verification before compiling.
 */

const DIRECTION_MAP = { RIGHT: 0, LEFT: 1, DOWN: 2, UP: 3 };
const LAYERING_MAP = { LONGEST_PATH: 0, NETWORK_SIMPLEX: 1, NS: 1 };
const PLACEMENT_MAP = { SIMPLE: 0, BRANDES_KOEPF: 1, "BRANDES-KOEPF": 1, BK: 1 };
const ROUTING_MAP = { ORTHOGONAL: 0, POLYLINE: 1 };
const CONSTRAINT_MAP = { NONE: 0, FIRST: 1, LAST: 2 };
const MAX_U64 = 0xffff_ffff_ffff_ffffn;

function parseEnum(map, value, fallback, label) {
  if (value === undefined || value === null) return fallback;
  if (typeof value === "number") return value >>> 0;
  const key = String(value).trim().toUpperCase();
  if (!(key in map)) throw new RangeError(`unknown ${label}: ${value}`);
  return map[key];
}

function parsePadding(raw) {
  if (raw === undefined || raw === null) return 24;
  if (typeof raw === "number") return raw;
  const s = String(raw).trim();
  const nums = s.match(/-?\d+(?:\.\d+)?/g);
  if (!nums || nums.length === 0) return Number(s);
  return Math.max(...nums.map(Number));
}

function parseSeed(raw) {
  const v = raw === undefined || raw === null ? 1 : raw;
  if (typeof v === "bigint") {
    if (v < 0n || v > MAX_U64) {
      throw new RangeError(`randomSeed must fit in u64 (0..${MAX_U64}), got ${v}`);
    }
    return v;
  }
  if (typeof v === "string") {
    const trimmed = v.trim();
    if (!/^\d+$/.test(trimmed)) {
      throw new RangeError(`randomSeed must be a non-negative integer, got ${v}`);
    }
    const parsed = BigInt(trimmed);
    if (parsed > MAX_U64) {
      throw new RangeError(`randomSeed must fit in u64 (0..${MAX_U64}), got ${v}`);
    }
    return parsed;
  }
  if (typeof v !== "number" || !Number.isSafeInteger(v) || v < 0) {
    throw new RangeError(`randomSeed must be a non-negative safe integer, got ${v}`);
  }
  return BigInt(v);
}

function toExactUint8Array(wasmBytes) {
  if (wasmBytes instanceof ArrayBuffer) {
    return new Uint8Array(wasmBytes);
  }
  if (ArrayBuffer.isView(wasmBytes)) {
    return new Uint8Array(wasmBytes.buffer, wasmBytes.byteOffset, wasmBytes.byteLength);
  }
  throw new TypeError("wasmBytes must be an ArrayBuffer or ArrayBufferView");
}

function toHex(buf) {
  const bytes = new Uint8Array(buf);
  let out = "";
  for (let i = 0; i < bytes.length; i++) {
    out += bytes[i].toString(16).padStart(2, "0");
  }
  return out;
}

/**
 * Compute SHA-256 hex digest using Web Crypto (`globalThis.crypto.subtle`).
 * @param {ArrayBuffer | ArrayBufferView} wasmBytes
 */
export async function sha256Hex(wasmBytes) {
  const subtle = globalThis.crypto?.subtle;
  if (!subtle || typeof subtle.digest !== "function") {
    throw new Error("crypto.subtle.digest is unavailable for WASM integrity check");
  }
  const view = toExactUint8Array(wasmBytes);
  const copy = view.slice();
  const digest = await subtle.digest("SHA-256", copy);
  return toHex(digest);
}

/**
 * Compute node-face anchor coordinates matching `direction` and `reversed`.
 */
export function edgeAnchors(sn, tn, dirCode, reversed) {
  const eff = reversed
    ? dirCode === 0 ? 1 : dirCode === 1 ? 0 : dirCode === 2 ? 3 : 2
    : dirCode;
  if (eff === 1) {
    return [
      { x: sn.x, y: sn.y + sn.height * 0.5 },
      { x: tn.x + tn.width, y: tn.y + tn.height * 0.5 },
    ];
  }
  if (eff === 2) {
    return [
      { x: sn.x + sn.width * 0.5, y: sn.y + sn.height },
      { x: tn.x + tn.width * 0.5, y: tn.y },
    ];
  }
  if (eff === 3) {
    return [
      { x: sn.x + sn.width * 0.5, y: sn.y },
      { x: tn.x + tn.width * 0.5, y: tn.y + tn.height },
    ];
  }
  return [
    { x: sn.x + sn.width, y: sn.y + sn.height * 0.5 },
    { x: tn.x, y: tn.y + tn.height * 0.5 },
  ];
}

/**
 * Compile and instantiate `sugiyama_wasm.wasm`, enforcing zero host imports and optional SHA-256 integrity.
 * @param {ArrayBuffer | ArrayBufferView} wasmBytes
 * @param {{ expectedSha256?: string | null }} [opts]
 */
export async function initSugiyama(wasmBytes, opts = {}) {
  const expectedSha256 = opts?.expectedSha256 ?? null;
  let compileBytes = toExactUint8Array(wasmBytes);
  if (expectedSha256 !== null) {
    if (typeof expectedSha256 !== "string" || !/^[0-9a-f]{64}$/i.test(expectedSha256)) {
      throw new TypeError("expectedSha256 must be a 64-character hex string");
    }
    // Snapshot once so hashing and compilation observe the exact same immutable bytes.
    compileBytes = compileBytes.slice();
    const actual = await sha256Hex(compileBytes);
    if (actual !== expectedSha256.toLowerCase()) {
      throw new Error(`sugiyama_wasm SHA-256 mismatch: expected ${expectedSha256.toLowerCase()}, got ${actual}`);
    }
  }
  const wasmApi = globalThis.WebAssembly;
  const mod = await wasmApi.compile(compileBytes);
  const imports = wasmApi.Module.imports(mod);
  if (imports.length !== 0) {
    throw new Error(`sugiyama_wasm must have zero imports, found ${imports.length}: ${JSON.stringify(imports)}`);
  }
  const instance = await wasmApi.instantiate(mod, {});
  const ex = instance.exports;

  function layoutFlat({
    widths,
    heights,
    edgeSrc,
    edgeTgt,
    constraints = null,
    labelWidths = null,
    labelHeights = null,
    options = {},
  }) {
    const n = widths.length;
    const m = edgeSrc.length;
    if (heights.length !== n) {
      throw new RangeError(`widths (${n}) and heights (${heights.length}) length mismatch`);
    }
    if (edgeTgt.length !== m) {
      throw new RangeError(`edgeSrc (${m}) and edgeTgt (${edgeTgt.length}) length mismatch`);
    }
    const hasConstraints = constraints !== null && constraints !== undefined && constraints.length > 0;
    if (hasConstraints && constraints.length !== n) {
      throw new RangeError(`constraints (${constraints.length}) != node count (${n})`);
    }
    const hasLabels =
      (labelWidths !== null && labelWidths !== undefined && labelWidths.length > 0) ||
      (labelHeights !== null && labelHeights !== undefined && labelHeights.length > 0);
    if (hasLabels && (!labelWidths || !labelHeights || labelWidths.length !== m || labelHeights.length !== m)) {
      throw new RangeError(`labelWidths/labelHeights must both match edge count (${m}) or be empty`);
    }
    if (hasLabels) {
      for (let i = 0; i < m; i++) {
        const lw = labelWidths[i];
        const lh = labelHeights[i];
        if (!Number.isFinite(lw) || lw < 0 || !Number.isFinite(lh) || lh < 0) {
          throw new RangeError(`edge ${i} has invalid label dimensions (${lw}, ${lh}); must be finite and >= 0`);
        }
      }
    }

    const dir = parseEnum(DIRECTION_MAP, options.direction, 0, "direction");
    const layering = parseEnum(LAYERING_MAP, options.layering, 1, "layering");
    const placement = parseEnum(PLACEMENT_MAP, options.nodePlacement ?? options.node_placement, 1, "nodePlacement");
    const routing = parseEnum(ROUTING_MAP, options.edgeRouting ?? options.edge_routing, 0, "edgeRouting");
    const sweeps = (options.crossingSweeps ?? options.crossing_sweeps ?? 12) >>> 0;
    const snn = Number(options.spacingNodeNode ?? options.spacing_node_node ?? 26);
    const sbl = Number(
      options.spacingBetweenLayers ??
        options.spacingNodeBetweenLayers ??
        options.spacing_node_between_layers ??
        56,
    );
    const edgeLabelSpacing = Number(options.edgeLabelSpacing ?? options.edge_label_spacing ?? 4);
    const padding = Number(options.padding ?? 24);
    const seed = parseSeed(options.randomSeed ?? options.random_seed);

    const allocRc = ex.sugiyama_alloc(n, m);
    if (allocRc !== 0) {
      throw new RangeError(`sugiyama_alloc(${n}, ${m}) rejected (code ${allocRc})`);
    }

    // Re-read buffer after alloc in case linear memory grew.
    let buf = ex.memory.buffer;
    if (n > 0) {
      new Float64Array(buf, ex.sugiyama_widths_ptr(), n).set(widths);
      new Float64Array(buf, ex.sugiyama_heights_ptr(), n).set(heights);
      if (hasConstraints) {
        new Uint8Array(buf, ex.sugiyama_constraints_ptr(), n).set(constraints);
      }
    }
    if (m > 0) {
      new Uint32Array(buf, ex.sugiyama_edge_src_ptr(), m).set(edgeSrc);
      new Uint32Array(buf, ex.sugiyama_edge_tgt_ptr(), m).set(edgeTgt);
      if (hasLabels) {
        new Float64Array(buf, ex.sugiyama_label_widths_ptr(), m).set(labelWidths);
        new Float64Array(buf, ex.sugiyama_label_heights_ptr(), m).set(labelHeights);
      }
    }

    const rc = hasLabels
      ? ex.sugiyama_layout_with_labels(
          n,
          m,
          hasConstraints ? 1 : 0,
          1,
          dir,
          layering,
          placement,
          routing,
          sweeps,
          snn,
          sbl,
          edgeLabelSpacing,
          padding,
          seed,
        )
      : ex.sugiyama_layout(
          n,
          m,
          hasConstraints ? 1 : 0,
          dir,
          layering,
          placement,
          routing,
          sweeps,
          snn,
          sbl,
          padding,
          seed,
        );
    if (rc !== 0) {
      throw new Error(`sugiyama_layout failed (code ${rc})`);
    }

    buf = ex.memory.buffer;
    const totalBends = ex.sugiyama_total_bends();
    return {
      width: ex.sugiyama_out_width(),
      height: ex.sugiyama_out_height(),
      totalBends,
      x: new Float64Array(buf, ex.sugiyama_out_x_ptr(), n).slice(),
      y: new Float64Array(buf, ex.sugiyama_out_y_ptr(), n).slice(),
      layer: new Uint32Array(buf, ex.sugiyama_out_layer_ptr(), n).slice(),
      bendStart: new Uint32Array(buf, ex.sugiyama_bend_start_ptr(), m).slice(),
      bendLen: new Uint32Array(buf, ex.sugiyama_bend_len_ptr(), m).slice(),
      bendX: new Float64Array(buf, ex.sugiyama_bend_x_ptr(), totalBends).slice(),
      bendY: new Float64Array(buf, ex.sugiyama_bend_y_ptr(), totalBends).slice(),
      reversed: new Uint8Array(buf, ex.sugiyama_reversed_ptr(), m).slice(),
      labelX: hasLabels ? new Float64Array(buf, ex.sugiyama_label_x_ptr(), m).slice() : new Float64Array(0),
      labelY: hasLabels ? new Float64Array(buf, ex.sugiyama_label_y_ptr(), m).slice() : new Float64Array(0),
      labelPlaced: hasLabels ? new Uint8Array(buf, ex.sugiyama_label_placed_ptr(), m).slice() : new Uint8Array(0),
    };
  }

  function elkLayout(graph) {
    const children = graph.children ?? [];
    for (const c of children) {
      if (Array.isArray(c.children) && c.children.length > 0) {
        throw new Error(`sugiyama_wasm supports flat graphs only; nested container "${c.id}" is unsupported`);
      }
    }
    const edges = graph.edges ?? [];
    const n = children.length;
    const m = edges.length;
    const idToIdx = new Map();
    const widths = new Float64Array(n);
    const heights = new Float64Array(n);
    for (let i = 0; i < n; i++) {
      const c = children[i];
      idToIdx.set(c.id, i);
      widths[i] = Number(c.width ?? 120);
      heights[i] = Number(c.height ?? 42);
    }
    const edgeSrc = new Uint32Array(m);
    const edgeTgt = new Uint32Array(m);
    for (let i = 0; i < m; i++) {
      const e = edges[i];
      const s = idToIdx.get(e.sources?.[0]);
      const t = idToIdx.get(e.targets?.[0]);
      if (s === undefined || t === undefined) {
        throw new Error(`edge "${e.id ?? i}" references unknown node id`);
      }
      edgeSrc[i] = s;
      edgeTgt[i] = t;
    }

    const lo = graph.layoutOptions ?? {};
    let constraints = null;
    if (children.some((c) => c.layoutOptions?.["elk.layered.layering.layerConstraint"])) {
      constraints = new Uint8Array(n);
      for (let i = 0; i < n; i++) {
        const raw = children[i].layoutOptions?.["elk.layered.layering.layerConstraint"];
        constraints[i] = parseEnum(CONSTRAINT_MAP, raw, 0, "layerConstraint");
      }
    }

    // Validate every defined edge-label dimension even if no label has positive area.
    let anyPositiveLabel = false;
    for (let i = 0; i < m; i++) {
      const lbl = edges[i].labels?.[0];
      if (!lbl) continue;
      const hasW = lbl.width !== undefined && lbl.width !== null;
      const hasH = lbl.height !== undefined && lbl.height !== null;
      if (!hasW && !hasH) continue;
      const w = hasW ? Number(lbl.width) : 0;
      const h = hasH ? Number(lbl.height) : 0;
      if (!Number.isFinite(w) || w < 0 || !Number.isFinite(h) || h < 0) {
        throw new RangeError(`edge "${edges[i].id ?? i}" has invalid label dimensions (${lbl.width}, ${lbl.height})`);
      }
      if (w > 0 && h > 0) anyPositiveLabel = true;
    }

    let labelWidths = null;
    let labelHeights = null;
    if (anyPositiveLabel) {
      labelWidths = new Float64Array(m);
      labelHeights = new Float64Array(m);
      for (let i = 0; i < m; i++) {
        const lbl = edges[i].labels?.[0];
        if (lbl && Number(lbl.width) > 0 && Number(lbl.height) > 0) {
          labelWidths[i] = Number(lbl.width);
          labelHeights[i] = Number(lbl.height);
        }
      }
    }

    const dir = lo["elk.direction"] ?? "RIGHT";
    const dirCode = parseEnum(DIRECTION_MAP, dir, 0, "direction");
    const seedOpt = lo["elk.randomSeed"];
    const res = layoutFlat({
      widths,
      heights,
      edgeSrc,
      edgeTgt,
      constraints,
      labelWidths,
      labelHeights,
      options: {
        direction: dirCode,
        layering: lo["elk.layered.layering.strategy"] ?? "NETWORK_SIMPLEX",
        nodePlacement: lo["elk.layered.nodePlacement.strategy"] ?? "BRANDES_KOEPF",
        edgeRouting: lo["elk.edgeRouting"] ?? "ORTHOGONAL",
        spacingNodeNode: lo["elk.spacing.nodeNode"] ?? 26,
        spacingBetweenLayers: lo["elk.layered.spacing.nodeNodeBetweenLayers"] ?? 56,
        edgeLabelSpacing: lo["elk.spacing.edgeLabel"] ?? 4,
        padding: parsePadding(lo["elk.padding"]),
        ...(seedOpt !== undefined && seedOpt !== null ? { randomSeed: seedOpt } : {}),
      },
    });

    const swapDims = dirCode === 2 || dirCode === 3;
    const outChildren = children.map((c, i) => ({
      ...c,
      width: swapDims ? heights[i] : widths[i],
      height: swapDims ? widths[i] : heights[i],
      x: res.x[i],
      y: res.y[i],
    }));

    const outEdges = edges.map((e, i) => {
      const s = edgeSrc[i];
      const t = edgeTgt[i];
      const bs = res.bendStart[i];
      const bl = res.bendLen[i];
      const bendPoints = [];
      for (let k = 0; k < bl; k++) {
        bendPoints.push({ x: res.bendX[bs + k], y: res.bendY[bs + k] });
      }
      const [startPoint, endPoint] = edgeAnchors(
        outChildren[s],
        outChildren[t],
        dirCode,
        res.reversed[i] === 1,
      );
      const outEdge = {
        ...e,
        sections: [
          {
            id: `${e.id ?? i}_s0`,
            startPoint,
            endPoint,
            bendPoints,
          },
        ],
      };
      if (labelWidths && res.labelPlaced[i] === 1 && e.labels?.[0]) {
        outEdge.labels = [
          { ...e.labels[0], x: res.labelX[i], y: res.labelY[i] },
          ...e.labels.slice(1),
        ];
      }
      return outEdge;
    });

    return {
      ...graph,
      width: res.width,
      height: res.height,
      children: outChildren,
      edges: outEdges,
    };
  }

  return { imports, layoutFlat, elkLayout };
}
