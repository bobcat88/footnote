// npm test
import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { createSugiyamaWorkerHandler } from "./sugiyamaWorker.js";
import { SUGIYAMA_WASM_SHA256 } from "./hybridLayout.js";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const wasmBytes = fs.readFileSync(path.join(__dirname, "sugiyama_wasm.wasm"));

test("sugiyamaWorker rejects layout before init, bad SHA-256, and unknown commands", async () => {
  const handle = createSugiyamaWorkerHandler();
  const replies = [];
  const graph = {
    id: "root",
    children: [{ id: "a", width: 100, height: 40 }, { id: "b", width: 100, height: 40 }],
    edges: [{ id: "e0", sources: ["a"], targets: ["b"] }],
  };

  await handle({ id: 1, type: "layout", graph }, (r) => replies.push(r));
  assert.equal(replies[0].ok, false);
  assert.match(replies[0].error, /not initialized/);

  await handle({ id: 2, type: "init", wasmBytes, expectedSha256: "f".repeat(64) }, (r) => replies.push(r));
  assert.equal(replies[1].ok, false);
  assert.match(replies[1].error, /SHA-256 mismatch/);

  await handle({ id: 3, type: "layout", graph }, (r) => replies.push(r));
  assert.equal(replies[2].ok, false);

  await handle({ id: 4, type: "init", wasmBytes, expectedSha256: SUGIYAMA_WASM_SHA256 }, (r) => replies.push(r));
  assert.equal(replies[3].ok, true);
  assert.deepEqual(replies[3].imports, []);

  await handle({ id: 5, type: "layout", graph }, (r) => replies.push(r));
  assert.equal(replies[4].ok, true);
  assert.equal(replies[4].result.children.length, 2);

  await handle({ id: 6, type: "bogus" }, (r) => replies.push(r));
  assert.equal(replies[5].ok, false);
  assert.match(replies[5].error, /unknown worker message type/);
});
