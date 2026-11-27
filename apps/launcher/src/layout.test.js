// npm test
import { test } from "node:test";
import assert from "node:assert/strict";
import {
  LANG_LAYOUT_KEY,
  LANG_LAYOUT_MODES,
  bridgeKindLabel,
  closure,
  engineLevel,
  filesLevel,
  langLabel,
  languageGroups,
  linkNames,
  loadLangLayout,
  normalizeLangLayout,
  saveLangLayout,
  shouldShowSwimlanes,
} from "./layout.js";

const map = {
  blocks: [
    { name: "src", files: 9, symbols: 120, entry: true, description: "The CLI", described_in: "Cargo.toml" },
    { name: "crates/core", files: 4, symbols: 40, entry: false },
    { name: "scripts", files: 2, symbols: 5, entry: true },
    { name: "tests", files: 3, symbols: 20, entry: true },
  ],
  links: [
    { from: "src", to: "crates/core", references: 12, symbols: [{ name: "state_dir" }], other_symbols: 3 },
    { from: "tests", to: "src", references: 4 },
  ],
  outside: [
    { package: "axum", version: "0.8", references: 9, class: "server", used_by: ["src"] },
    { package: "rusqlite", version: "0.37", references: 30, class: "database", used_by: ["crates/core"] },
    { package: "rusqlite", version: "0.32", references: 2, class: "database", used_by: ["crates/core"] },
    { package: "anyhow", version: "1", references: 50, class: null, used_by: ["src"] },
  ],
};

test("level 1 keeps unlinked non-test blocks visible, hides test blocks, and adds calls in and calls out", () => {
  const L = engineLevel(map);
  assert.deepEqual(L.nodes.map((n) => n.id), ["in:axum", "src", "crates/core", "scripts", "out:database"]);
  assert.deepEqual(L.hidden, ["tests"]);
  assert.deepEqual(L.nodes.at(-1).packages.map((p) => p.name), ["rusqlite"]);
  const src = L.nodes.find((n) => n.id === "src");
  assert.equal(src.desc, "The CLI");
  assert.equal(src.drill, "files:src");
  assert.deepEqual(L.edges.map((e) => [e.from, e.to, e.label]), [
    ["src", "crates/core", "12"], ["in:axum", "src", "HTTP"], ["crates/core", "out:database", "rusqlite"],
  ]);
  assert.equal(L.edges[0].names, "state_dir +3");
});

test("polyglot non-test blocks with zero intra-language links stay visible while test/fixture blocks hide", () => {
  const L = engineLevel({
    blocks: [
      { name: "src", files: 4, symbols: 20 },
      { name: "crates/core", files: 3, symbols: 15 },
      { name: "apps/launcher", files: 5, symbols: 30 },
      { name: "crates/pyext", files: 2, symbols: 10 },
      { name: "docs", files: 2, symbols: 0 },
      { name: "tests", files: 2, symbols: 8 },
      { name: "benches/perf", files: 1, symbols: 4 },
      { name: "examples/demo", files: 1, symbols: 3 },
      { name: "e2e", files: 1, symbols: 2 },
      { name: "fixtures/sample", files: 1, symbols: 2 },
    ],
    links: [{ from: "src", to: "crates/core", references: 5 }],
    outside: [],
  });
  assert.deepEqual(L.nodes.map((n) => n.id), ["src", "crates/core", "apps/launcher", "crates/pyext"]);
  assert.deepEqual(L.hidden, ["tests", "benches/perf", "examples/demo", "e2e", "fixtures/sample"]);
});

test("when all product blocks lack links alongside tests, product blocks stay shown and tests hide", () => {
  const L = engineLevel({
    blocks: [
      { name: "apps/web", files: 4, symbols: 12 },
      { name: "py/worker", files: 2, symbols: 8 },
      { name: "tests", files: 3, symbols: 14 },
    ],
    links: [],
    outside: [],
  });
  assert.deepEqual(L.nodes.map((n) => n.id), ["apps/web", "py/worker"]);
  assert.deepEqual(L.hidden, ["tests"]);
});

test("a repo with only test or aside blocks still draws them", () => {
  const L = engineLevel({
    blocks: [{ name: "tests", files: 2, symbols: 9 }, { name: "examples/a", files: 1, symbols: 2 }],
    links: [],
    outside: [],
  });
  assert.deepEqual(L.nodes.map((n) => n.id), ["tests", "examples/a"]);
  assert.deepEqual(L.hidden, []);
});

test("a project with one block still draws it", () => {
  const L = engineLevel({ blocks: [{ name: ".", files: 1, symbols: 3 }], links: [], outside: [] });
  assert.deepEqual(L.nodes.map((n) => [n.id, n.drill]), [[".", null]]);
});

test("level 2 names files inside the block and keeps their docs", () => {
  const L = filesLevel({ blocks: [{ name: "src/app.rs", files: 1, symbols: 9, lines: 40, description: "The app." }], links: [] }, "src");
  assert.deepEqual([L.nodes[0].title, L.nodes[0].desc, L.nodes[0].stats.lines], ["app.rs", "The app.", 40]);
});

test("impact goes up to what a change affects and down to what it relies on", () => {
  const edges = [{ from: "a", to: "b" }, { from: "b", to: "c" }, { from: "c", to: "a" }, { from: "d", to: "b" }];
  assert.deepEqual([...closure(edges, "b", "down")].sort(), ["a", "c"]);
  assert.deepEqual([...closure(edges, "b", "up")].sort(), ["a", "c", "d"]);
  assert.deepEqual([...closure(edges, "b", "up", 1)].sort(), ["a", "d"]);
});

test("link names list the top names and count the rest", () => {
  assert.equal(linkNames({ symbols: [{ name: "a" }, { name: "b" }], other_symbols: 28 }), "a, b +28");
  assert.equal(linkNames({ references: 4 }), "");
});

test("polyglot language metadata, languageGroups, and cross-language bridges map cleanly", () => {
  const L = engineLevel({
    blocks: [
      {
        name: "src-tauri",
        files: 3,
        symbols: 30,
        language: "rust",
        languages: [{ name: "rust", files: 3, symbols: 30 }],
      },
      {
        name: "apps/launcher",
        files: 5,
        symbols: 40,
        language: "javascript",
        languages: [{ name: "javascript", files: 5, symbols: 40 }],
      },
      {
        name: "pyapp",
        files: 2,
        symbols: 12,
        language: "python",
        languages: [{ name: "python", files: 2, symbols: 12 }],
      },
      {
        name: "tests",
        files: 1,
        symbols: 5,
        language: "rust",
        languages: [{ name: "rust", files: 1, symbols: 5 }],
      },
    ],
    links: [],
    bridges: [
      {
        from: "apps/launcher",
        to: "src-tauri",
        kind: "tauri_ipc",
        origin: "static_bridge",
        label: "tauri: sync_now",
        items: ["sync_now"],
        count: 1,
        evidence: ["apps/launcher/src/Code.jsx:12", "src-tauri/src/lib.rs:42"],
      },
      {
        from: "tests",
        to: "src-tauri",
        kind: "http_route",
        items: ["GET /health"],
        count: 1,
      },
    ],
    outside: [],
  });

  assert.equal(L.nodes.find((n) => n.id === "src-tauri").language, "rust");
  assert.deepEqual(
    L.languages.map((l) => [l.id, l.label, l.blocks, l.symbols]),
    [
      ["javascript", "JavaScript", 1, 40],
      ["rust", "Rust", 1, 30],
      ["python", "Python", 1, 12],
    ],
  );
  // Bridges involving hidden test blocks are filtered out; active product bridges flow through edges and closure.
  assert.equal(L.bridges.length, 1);
  assert.equal(L.bridges[0].bridge, true);
  assert.equal(L.bridges[0].bridgeKind, "tauri_ipc");
  assert.deepEqual([...closure(L.edges, "apps/launcher", "down")], ["src-tauri"]);
  assert.deepEqual([...closure(L.edges, "src-tauri", "up")], ["apps/launcher"]);

  const groups = languageGroups(L.nodes);
  assert.deepEqual(groups.map((g) => g.id), ["javascript", "rust", "python"]);
  assert.equal(langLabel("typescript"), "TypeScript");
  assert.equal(bridgeKindLabel("pyo3"), "PyO3 FFI");

  const F = filesLevel(
    {
      blocks: [{ name: "src/app.ts", files: 1, symbols: 9, lines: 20, language: "typescript", languages: [{ name: "typescript", files: 1, symbols: 9 }] }],
      links: [],
      bridges: [],
    },
    "src",
  );
  assert.equal(F.nodes[0].language, "typescript");
});

test("language layout defaults to split, persists unified/split, and gates swimlanes properly", () => {
  assert.deepEqual(LANG_LAYOUT_MODES.map((m) => m.id), ["split", "unified"]);
  assert.equal(normalizeLangLayout(undefined), "split");
  assert.equal(normalizeLangLayout("split"), "split");
  assert.equal(normalizeLangLayout("bogus"), "split");
  assert.equal(normalizeLangLayout("unified"), "unified");

  const mem = new Map();
  const store = {
    getItem: (k) => (mem.has(k) ? mem.get(k) : null),
    setItem: (k, v) => mem.set(k, v),
  };
  assert.equal(loadLangLayout(store), "split");
  assert.equal(saveLangLayout("unified", store), "unified");
  assert.equal(mem.get(LANG_LAYOUT_KEY), "unified");
  assert.equal(loadLangLayout(store), "unified");
  assert.equal(saveLangLayout("split", store), "split");
  assert.equal(loadLangLayout(store), "split");

  const broken = { getItem: () => { throw new Error("denied"); }, setItem: () => { throw new Error("denied"); } };
  assert.equal(loadLangLayout(broken), "split");
  assert.equal(saveLangLayout("unified", broken), "unified");

  assert.equal(shouldShowSwimlanes(true, "split", 3), true);
  assert.equal(shouldShowSwimlanes(true, "unified", 3), false);
  assert.equal(shouldShowSwimlanes(true, "split", 1), false);
  assert.equal(shouldShowSwimlanes(false, "split", 3), false);
});

test("skills and agent-skills blocks hide into hidden when product blocks exist", () => {
  const L = engineLevel({
    blocks: [
      { name: "src", files: 5, symbols: 40, language: "rust" },
      { name: "crates/core", files: 3, symbols: 25, language: "rust" },
      { name: "skills/review-code", files: 2, symbols: 8, language: "javascript" },
      { name: "skills/launch-website", files: 2, symbols: 6, language: "javascript" },
      { name: "agent-skills/custom", files: 1, symbols: 4, language: "python" },
    ],
    links: [
      { from: "src", to: "crates/core", references: 5 },
      { from: "skills/review-code", to: "skills/launch-website", references: 2 },
    ],
    outside: [],
  });
  assert.deepEqual(L.nodes.map((n) => n.id), ["src", "crates/core"]);
  assert.deepEqual(L.hidden, ["skills/review-code", "skills/launch-website", "agent-skills/custom"]);
});
