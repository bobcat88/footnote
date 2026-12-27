import { test } from "node:test";
import assert from "node:assert/strict";
import {
  IO_CATEGORIES,
  blockOfPath,
  directionLabel,
  filterIoMap,
  matchesDirection,
  matchesScope,
  nextCategoryId,
  nodeIdForEvidence,
} from "./ioMap.js";

const sample = {
  root: "D:/work/atlas-api",
  indexed: true,
  files: [
    {
      name: "data/orders.csv",
      direction: "input",
      detail: "read",
      occurrences: 1,
      evidence: [{ path: "src/jobs/export.rs", line: 18, cite: "src/jobs/export.rs:18", direction: "input" }],
    },
    {
      name: "data/report.csv",
      direction: "output",
      detail: "write",
      occurrences: 1,
      evidence: [{ path: "src/jobs/export.rs", line: 42, cite: "src/jobs/export.rs:42", direction: "output" }],
    },
  ],
  config: [
    {
      name: "Cargo.toml",
      direction: "input",
      detail: "config_file",
      occurrences: 1,
      evidence: [{ path: "Cargo.toml", line: 1, cite: "Cargo.toml:1", direction: "input" }],
    },
  ],
  env_vars: [
    {
      name: "DATABASE_URL",
      direction: "input",
      detail: "env",
      occurrences: 2,
      evidence: [
        { path: "crates/store/src/orders.rs", line: 11, cite: "crates/store/src/orders.rs:11", direction: "input" },
        { path: "src/config.rs", line: 9, cite: "src/config.rs:9", direction: "input" },
      ],
    },
  ],
  tables: [
    {
      name: "orders",
      direction: "both",
      detail: "table",
      occurrences: 2,
      evidence: [
        { path: "crates/store/src/orders.rs", line: 27, cite: "crates/store/src/orders.rs:27", direction: "input" },
        { path: "crates/store/src/orders.rs", line: 64, cite: "crates/store/src/orders.rs:64", direction: "output" },
      ],
    },
  ],
  routes: [
    {
      name: "POST /v1/orders",
      direction: "input",
      detail: "http:POST",
      occurrences: 1,
      evidence: [{ path: "src/routes/orders.rs", line: 15, cite: "src/routes/orders.rs:15", direction: "input" }],
    },
  ],
};

test("defines all five typed I/O categories in stable display order", () => {
  assert.deepEqual(
    IO_CATEGORIES.map((c) => c.id),
    ["files", "config", "env_vars", "tables", "routes"],
  );
});

test("blockOfPath mirrors Rust code-map depth-2 block grouping", () => {
  assert.equal(blockOfPath("crates/store/src/orders.rs"), "crates/store");
  assert.equal(blockOfPath("src/routes/orders.rs"), "src/routes");
  assert.equal(blockOfPath("src/app.rs"), "src");
  assert.equal(blockOfPath("Cargo.toml"), ".");
  assert.equal(blockOfPath("crates\\store\\src\\orders.rs"), "crates/store");
  assert.equal(blockOfPath("billing/src/main/java/com/example/billing/App.java"), "billing");
  assert.equal(blockOfPath("site/src/index.js"), "site");
  assert.equal(blockOfPath("src/lib/util.rs"), "src/lib");
  assert.equal(blockOfPath("src/app/routes.rs"), "src/app");
});

test("matchesScope handles block scope (level 1) and exact file scope (level 2)", () => {
  assert.equal(matchesScope("crates/store/src/orders.rs", "crates/store", true), true);
  assert.equal(matchesScope("src/routes/orders.rs", "src", true), true);
  assert.equal(matchesScope("src/routes/orders.rs", "crates/store", true), false);
  assert.equal(matchesScope("Cargo.toml", ".", true), true);
  assert.equal(matchesScope("src/routes/orders.rs", "src/routes/orders.rs", false), true);
  assert.equal(matchesScope("src/routes/invoices.rs", "src/routes/orders.rs", false), false);
});

test("filterIoMap scopes by block, filters by direction and query, and counts accurately", () => {
  const all = filterIoMap(sample);
  assert.equal(all.counts.total, 6);
  assert.equal(all.visibleTotal, 6);
  assert.equal(all.sections.length, 5);

  const storeOnly = filterIoMap(sample, { scopeId: "crates/store", engine: true });
  assert.equal(storeOnly.counts.env_vars, 1);
  assert.equal(storeOnly.counts.tables, 1);
  assert.equal(storeOnly.counts.routes, 0);
  assert.equal(storeOnly.counts.total, 2);
  assert.equal(storeOnly.unscopedTotal, 6);

  // `both` direction matches both input and output filters.
  assert.equal(matchesDirection("both", "input"), true);
  assert.equal(matchesDirection("both", "output"), true);
  const outputs = filterIoMap(sample, { direction: "output" });
  assert.equal(outputs.counts.files, 1);
  assert.equal(outputs.counts.tables, 1);
  assert.equal(outputs.counts.routes, 0);

  const searched = filterIoMap(sample, { query: "orders.rs" });
  assert.equal(searched.counts.env_vars, 1);
  assert.equal(searched.counts.tables, 1);
  assert.equal(searched.counts.routes, 1);
  assert.equal(searched.counts.files, 0);

  const routesOnly = filterIoMap(sample, { category: "routes" });
  assert.equal(routesOnly.sections.length, 1);
  assert.equal(routesOnly.sections[0].id, "routes");
  assert.equal(routesOnly.visibleTotal, 1);
});

test("filterIoMap handles null/empty payloads safely", () => {
  const empty = filterIoMap(null);
  assert.equal(empty.counts.total, 0);
  assert.equal(empty.visibleTotal, 0);
  assert.equal(empty.sections.length, 5);
});

test("nodeIdForEvidence maps citations back to the active Architecture Map node", () => {
  const blockNodes = [
    { id: "src", kind: "block", path: "src" },
    { id: "crates/store", kind: "block", path: "crates/store" },
  ];
  assert.equal(nodeIdForEvidence("crates/store/src/orders.rs", blockNodes, true), "crates/store");
  assert.equal(nodeIdForEvidence("src/routes/orders.rs", blockNodes, true), "src");
  assert.equal(nodeIdForEvidence("Cargo.toml", blockNodes, true), null);

  const fileNodes = [{ id: "src/routes/orders.rs", kind: "file", path: "src/routes/orders.rs" }];
  assert.equal(nodeIdForEvidence("src/routes/orders.rs", fileNodes, false), "src/routes/orders.rs");
  assert.equal(nodeIdForEvidence("src/config.rs", fileNodes, false), null);
});

test("directionLabel and keyboard category cycling behave deterministically", () => {
  assert.equal(directionLabel("input"), "in");
  assert.equal(directionLabel("output"), "out");
  assert.equal(directionLabel("both"), "in / out");

  assert.equal(nextCategoryId("all", "ArrowRight"), "files");
  assert.equal(nextCategoryId("routes", "ArrowRight"), "all");
  assert.equal(nextCategoryId("all", "ArrowLeft"), "routes");
  assert.equal(nextCategoryId("tables", "Home"), "all");
  assert.equal(nextCategoryId("files", "End"), "routes");
  assert.equal(nextCategoryId("files", "Enter"), null);
});
