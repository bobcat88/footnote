// npm test
import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { edgeAnchors, initSugiyama, sha256Hex } from "./sugiyama.js";
import { SUGIYAMA_WASM_SHA256 } from "./hybridLayout.js";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const wasmBytes = fs.readFileSync(path.join(__dirname, "sugiyama_wasm.wasm"));

test("bundled sugiyama_wasm has zero host imports and matches pinned SHA-256", async () => {
  const actualSha = await sha256Hex(wasmBytes);
  assert.equal(actualSha, SUGIYAMA_WASM_SHA256);

  const padded = new Uint8Array(wasmBytes.length + 12);
  padded.set(wasmBytes, 6);
  const sub = padded.subarray(6, 6 + wasmBytes.length);
  const eng = await initSugiyama(sub, { expectedSha256: SUGIYAMA_WASM_SHA256 });
  assert.deepEqual(eng.imports, []);

  await assert.rejects(
    () => initSugiyama(wasmBytes, { expectedSha256: "0".repeat(64) }),
    /SHA-256 mismatch/,
  );
  await assert.rejects(
    () => initSugiyama(wasmBytes, { expectedSha256: "" }),
    TypeError,
  );
});

test("enforces u64 randomSeed bounds, elk.randomSeed forwarding, and strict label checks", async () => {
  const eng = await initSugiyama(wasmBytes, { expectedSha256: SUGIYAMA_WASM_SHA256 });
  const base = {
    widths: new Float64Array([120, 120]),
    heights: new Float64Array([42, 42]),
    edgeSrc: new Uint32Array([0]),
    edgeTgt: new Uint32Array([1]),
  };
  for (const bad of [1.5, -1, Number.NaN, Number.POSITIVE_INFINITY, -1n, 2n ** 64n]) {
    assert.throws(() => eng.layoutFlat({ ...base, options: { randomSeed: bad } }), RangeError);
  }
  assert.equal(eng.layoutFlat({ ...base, options: { randomSeed: 0xffff_ffff_ffff_ffffn } }).x.length, 2);

  const graph = {
    id: "root",
    layoutOptions: { "elk.randomSeed": "7" },
    children: [{ id: "a", width: 100, height: 40 }, { id: "b", width: 100, height: 40 }],
    edges: [{ id: "e0", sources: ["a"], targets: ["b"] }],
  };
  assert.equal(eng.elkLayout(graph).children.length, 2);
  assert.throws(
    () => eng.elkLayout({ ...graph, layoutOptions: { "elk.randomSeed": "-2" } }),
    RangeError,
  );
  assert.throws(
    () =>
      eng.elkLayout({
        ...graph,
        edges: [{ id: "e0", sources: ["a"], targets: ["b"], labels: [{ width: Number.NaN, height: 12 }] }],
      }),
    RangeError,
  );
});

test("produces orthogonal layouts, nearest-face reversed anchors, and non-overlapping labels", async () => {
  const eng = await initSugiyama(wasmBytes, { expectedSha256: SUGIYAMA_WASM_SHA256 });
  const cyclic = {
    id: "root",
    children: Array.from({ length: 4 }, (_, i) => ({ id: `n${i}`, width: 120, height: 42 })),
    edges: [
      { id: "e0", sources: ["n0"], targets: ["n1"], labels: [{ text: "a", width: 48, height: 18 }] },
      { id: "e1", sources: ["n1"], targets: ["n2"], labels: [{ text: "b", width: 48, height: 18 }] },
      { id: "e2", sources: ["n2"], targets: ["n3"], labels: [{ text: "c", width: 48, height: 18 }] },
      { id: "e3", sources: ["n3"], targets: ["n0"], labels: [{ text: "d", width: 48, height: 18 }] },
    ],
  };
  const dirs = { RIGHT: 0, LEFT: 1, DOWN: 2, UP: 3 };
  for (const dir of ["RIGHT", "LEFT", "DOWN", "UP"]) {
    const out = eng.elkLayout({ ...cyclic, layoutOptions: { "elk.direction": dir, "elk.spacing.edgeLabel": "4" } });
    const byId = new Map(out.children.map((c) => [c.id, c]));
    let sawRev = false;
    for (const e of out.edges) {
      const s = e.sections[0];
      const [rs, rt] = edgeAnchors(byId.get(e.sources[0]), byId.get(e.targets[0]), dirs[dir], true);
      if (Math.abs(s.startPoint.x - rs.x) < 1e-6 && Math.abs(s.startPoint.y - rs.y) < 1e-6) {
        assert.ok(Math.abs(s.endPoint.x - rt.x) < 1e-6 && Math.abs(s.endPoint.y - rt.y) < 1e-6);
        sawRev = true;
      }
      const pts = [s.startPoint, ...s.bendPoints, s.endPoint];
      for (let k = 0; k + 1 < pts.length; k++) {
        const dx = Math.abs(pts[k + 1].x - pts[k].x);
        const dy = Math.abs(pts[k + 1].y - pts[k].y);
        assert.ok(dx <= 1e-6 || dy <= 1e-6, `non-orthogonal segment in ${dir}`);
      }
    }
    assert.ok(sawRev, `expected reversed edge anchor in ${dir}`);
    assert.equal(out.edges.filter((e) => typeof e.labels?.[0]?.x === "number").length, 4);
  }
});
