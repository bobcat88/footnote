// npm test
import { test } from "node:test";
import assert from "node:assert/strict";
import { buildRailKpis, nextRailKpiId } from "./railKpi.js";

test("buildRailKpis formats live memory, recall, graph, and dirty git counts", () => {
  const status = {
    products: {
      memory: { built: true, memories: 15_804, saved_last_7_days: 41, recalls_last_7_days: 1139 },
      code: { built: true, graphs: 13 },
    },
  };
  const projects = {
    projects: [
      { name: "a", exists: true, git: { uncommitted: 0 } },
      { name: "b", exists: true, git: { uncommitted: 5 } },
      { name: "gone", exists: false, git: { uncommitted: 9 } },
      { name: "c", exists: true, git: { uncommitted: 2 } },
    ],
  };

  const kpis = buildRailKpis(status, projects);
  assert.deepEqual(
    kpis.map((k) => [k.id, k.label, k.value, k.tone]),
    [
      ["memories", "MEM", "15.8K", "acc"],
      ["recalls", "7D", "1.1K", "c2"],
      ["graphs", "CODE", "13", "ok"],
      ["dirty", "GIT", "2", "bad"],
    ],
  );
  assert.match(kpis[0].detail, /15,804 memories · 41 saved this week/);
  assert.match(kpis[3].detail, /2 projects with uncommitted changes/);
});

test("buildRailKpis handles loading state and clean git state", () => {
  const loading = buildRailKpis(undefined, undefined);
  assert.deepEqual(loading.map((k) => k.value), ["–", "–", "–", "–"]);

  const clean = buildRailKpis(
    { products: { memory: { memories: 363, saved_last_7_days: 12, recalls_last_7_days: 200 }, code: { built: true, graphs: 1 } } },
    { projects: [{ name: "a", exists: true, git: { uncommitted: 0 } }] },
  );
  const git = clean.find((k) => k.id === "dirty");
  assert.equal(git.value, "0");
  assert.equal(git.tone, "ok");
  assert.equal(git.detail, "Every project is committed");
  assert.equal(clean.find((k) => k.id === "graphs").detail, "1 code graph");
});

test("nextRailKpiId advances and wraps cleanly", () => {
  const kpis = buildRailKpis(undefined, undefined);
  assert.equal(nextRailKpiId(kpis, "memories"), "recalls");
  assert.equal(nextRailKpiId(kpis, "dirty"), "memories");
  assert.equal(nextRailKpiId(kpis, "unknown"), "memories");
});
