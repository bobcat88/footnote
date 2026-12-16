import { describe, it } from "node:test";
import assert from "node:assert/strict";
import {
  constellationNeighbors,
  layoutConstellation,
  nodeAccentToken,
  prefersReducedMotion,
} from "./coolView.js";

describe("coolView constellation layout", () => {
  it("handles empty graphs cleanly", () => {
    const res = layoutConstellation({ nodes: [], edges: [] });
    assert.deepEqual(res.nodes, []);
    assert.deepEqual(res.edges, []);
    assert.equal(res.reducedMotion, false);
  });

  it("centers a single-node graph", () => {
    const res = layoutConstellation(
      { nodes: [{ id: "crates/core", kind: "block", title: "core", stats: { symbols: 42 } }], edges: [] },
      { width: 800, height: 500 },
    );
    assert.equal(res.nodes.length, 1);
    assert.equal(res.nodes[0].x, 400);
    assert.equal(res.nodes[0].y, 250);
    assert.equal(res.edges.length, 0);
  });

  it("produces deterministic coordinates regardless of input node order", () => {
    const nodesA = [
      { id: "crates/alpha", kind: "block", title: "alpha", language: "rust", stats: { symbols: 120 } },
      { id: "crates/beta", kind: "block", title: "beta", language: "typescript", stats: { symbols: 60 } },
      { id: "apps/web", kind: "block", title: "web", language: "javascript", stats: { symbols: 30 } },
      { id: "out:database", kind: "outside", title: "Databases" },
    ];
    const nodesB = [nodesA[3], nodesA[1], nodesA[0], nodesA[2]];
    const edges = [
      { from: "apps/web", to: "crates/beta", refs: 12 },
      { from: "crates/beta", to: "crates/alpha", bridge: true, bridgeKind: "tauri_ipc", count: 4 },
      { from: "crates/alpha", to: "out:database", outside: true },
    ];

    const layoutA = layoutConstellation({ nodes: nodesA, edges }, { width: 960, height: 640 });
    const layoutB = layoutConstellation({ nodes: nodesB, edges }, { width: 960, height: 640 });

    assert.equal(layoutA.nodes.length, 4);
    assert.equal(layoutA.edges.length, 3);
    assert.deepEqual(
      layoutA.nodes.map((n) => ({ id: n.id, x: n.x, y: n.y, r: n.r })),
      layoutB.nodes.map((n) => ({ id: n.id, x: n.x, y: n.y, r: n.r })),
    );
    for (const n of layoutA.nodes) {
      assert.ok(n.x >= 68 && n.x <= 960 - 68);
      assert.ok(n.y >= 68 && n.y <= 640 - 68);
      assert.ok(n.drift.ax > 0 || n.drift.ay > 0);
    }
  });

  it("zeroes ambient drift when reducedMotion is enabled", () => {
    const level = {
      nodes: [
        { id: "a", kind: "block", title: "a", stats: { symbols: 10 } },
        { id: "b", kind: "block", title: "b", stats: { symbols: 20 } },
      ],
      edges: [{ from: "a", to: "b", refs: 5 }],
    };
    const res = layoutConstellation(level, { reducedMotion: true });
    assert.equal(res.reducedMotion, true);
    for (const n of res.nodes) {
      assert.deepEqual(n.drift, { ax: 0, ay: 0, phase: 0, duration: 0 });
    }
  });

  it("computes direct neighbors, upstream, downstream, and incident edges", () => {
    const edges = [
      { from: "ui", to: "api", refs: 4 },
      { from: "api", to: "db", refs: 9 },
      { from: "worker", to: "db", refs: 2 },
    ];
    const res = constellationNeighbors(edges, "api");
    assert.equal(res.selectedId, "api");
    assert.deepEqual([...res.up], ["ui"]);
    assert.deepEqual([...res.down], ["db"]);
    assert.deepEqual([...res.neighbors].sort(), ["db", "ui"]);
    assert.deepEqual([...res.incidentEdgeIndices], [0, 1]);

    const empty = constellationNeighbors(edges, null);
    assert.equal(empty.neighbors.size, 0);
    assert.equal(empty.incidentEdgeIndices.size, 0);
  });

  it("reads prefersReducedMotion safely and maps node accent tokens", () => {
    assert.equal(prefersReducedMotion(undefined), false);
    assert.equal(prefersReducedMotion({ matchMedia: () => ({ matches: true }) }), true);
    assert.equal(prefersReducedMotion({ matchMedia: () => ({ matches: false }) }), false);
    assert.equal(nodeAccentToken({ kind: "block", language: "rust" }), "var(--c4)");
    assert.equal(nodeAccentToken({ kind: "outside" }), "var(--mute)");
    assert.equal(nodeAccentToken({ kind: "actor" }), "var(--acc2)");
  });
});
