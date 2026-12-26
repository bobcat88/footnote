// npm test
import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import {
  FAST_FLAT_LAYOUT_KEY,
  SUGIYAMA_WASM_SHA256,
  createCodeMapLayoutEngine,
  createHybridLayoutEngine,
  hasNestedContainers,
  loadFastFlatLayout,
  saveFastFlatLayout,
} from "./hybridLayout.js";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const wasmBytes = fs.readFileSync(path.join(__dirname, "sugiyama_wasm.wasm"));

function makeDenseFlat(n = 65) {
  return {
    id: "root",
    children: Array.from({ length: n }, (_, i) => ({ id: `n${i}`, width: 120, height: 42 })),
    edges: Array.from({ length: n - 1 }, (_, i) => ({ id: `e${i}`, sources: [`n${i}`], targets: [`n${i + 1}`] })),
  };
}

function makeFakeWorker(impl) {
  const listeners = new Map();
  let terminated = false;
  return {
    addEventListener(evt, fn) {
      if (!listeners.has(evt)) listeners.set(evt, new Set());
      listeners.get(evt).add(fn);
    },
    removeEventListener(evt, fn) {
      listeners.get(evt)?.delete(fn);
    },
    postMessage(msg) {
      const emit = (evt, payload) => {
        for (const fn of [...(listeners.get(evt) ?? [])]) fn(payload);
      };
      impl(msg, emit);
    },
    async terminate() {
      terminated = true;
    },
    listenerCount(evt) {
      return listeners.get(evt)?.size ?? 0;
    },
    get terminated() {
      return terminated;
    },
  };
}

test("fast flat layout flag defaults ON, supports explicit opt-out, and handles broken storage", () => {
  const mem = new Map();
  const store = {
    getItem: (k) => (mem.has(k) ? mem.get(k) : null),
    setItem: (k, v) => mem.set(k, v),
  };
  assert.equal(loadFastFlatLayout(store), true);
  mem.set(FAST_FLAT_LAYOUT_KEY, "");
  assert.equal(loadFastFlatLayout(store), true);
  mem.set(FAST_FLAT_LAYOUT_KEY, undefined);
  assert.equal(loadFastFlatLayout({ getItem: () => undefined }), true);
  assert.equal(saveFastFlatLayout(false, store), false);
  assert.equal(mem.get(FAST_FLAT_LAYOUT_KEY), "off");
  assert.equal(loadFastFlatLayout(store), false);
  mem.set(FAST_FLAT_LAYOUT_KEY, "OFF");
  assert.equal(loadFastFlatLayout(store), false);
  mem.set(FAST_FLAT_LAYOUT_KEY, "0");
  assert.equal(loadFastFlatLayout(store), false);
  mem.set(FAST_FLAT_LAYOUT_KEY, " 0 ");
  assert.equal(loadFastFlatLayout(store), false);
  mem.set(FAST_FLAT_LAYOUT_KEY, "false");
  assert.equal(loadFastFlatLayout(store), false);
  assert.equal(saveFastFlatLayout(true, store), true);
  assert.equal(mem.get(FAST_FLAT_LAYOUT_KEY), "on");
  assert.equal(loadFastFlatLayout(store), true);

  const broken = {
    getItem: () => { throw new Error("denied"); },
    setItem: () => { throw new Error("denied"); },
  };
  assert.equal(loadFastFlatLayout(broken), true);
  assert.equal(saveFastFlatLayout(false, broken), false);
});

test("createCodeMapLayoutEngine defaults to hybrid and keeps ELK untouched when flag is off", () => {
  const elk = { async layout(g) { return { ...g, via: "elk" }; }, terminateWorker() {} };
  const offEng = createCodeMapLayoutEngine({ createElkEngine: () => elk, fastFlat: false });
  assert.equal(offEng, elk);
  const defEng = createCodeMapLayoutEngine({ createElkEngine: () => elk });
  assert.notEqual(defEng, elk);
  assert.equal(typeof defEng.layoutWithMeta, "function");
});

test("hybrid engine routes compound, small flat, large flat, and fallback cleanly", async () => {
  let elkCalls = 0;
  let elkTerminated = 0;
  const fakeElk = {
    async layout(g) {
      elkCalls++;
      return { ...g, via: "elk" };
    },
    terminateWorker() {
      elkTerminated++;
    },
  };
  const compound = { id: "root", children: [{ id: "g", children: [{ id: "a", width: 100, height: 40 }] }], edges: [] };
  const emptyBox = { id: "root", children: [{ id: "g", children: [], width: 100, height: 40 }], edges: [] };
  assert.equal(hasNestedContainers(compound), true);
  assert.equal(hasNestedContainers(emptyBox), false);

  let loads = 0;
  const hybrid = createHybridLayoutEngine({
    wasmBytes: async () => {
      loads++;
      return wasmBytes;
    },
    expectedSha256: SUGIYAMA_WASM_SHA256,
    elkEngine: fakeElk,
  });

  const c = await hybrid.layoutWithMeta(compound);
  assert.equal(c.engine, "elkjs-compound");
  assert.equal(loads, 0);

  const s = await hybrid.layoutWithMeta(emptyBox);
  assert.equal(s.engine, "elkjs-small-flat");
  assert.equal(loads, 0);

  const dense = makeDenseFlat(65);
  const d = await hybrid.layoutWithMeta(dense);
  assert.equal(d.engine, "sugiyama-wasm");
  assert.equal(loads, 1);
  assert.equal(d.result.children.length, 65);

  const [p1, p2] = await Promise.all([hybrid.layoutWithMeta(compound), hybrid.layoutWithMeta(dense)]);
  assert.equal(p1.engine, "elkjs-compound");
  assert.equal(p2.engine, "sugiyama-wasm");

  const bad = makeDenseFlat(65);
  bad.children[0].width = Number.NaN;
  const fb = await hybrid.layoutWithMeta(bad);
  assert.equal(fb.engine, "elkjs-fallback");
  assert.equal(fb.result.via, "elk");
  assert.equal(elkCalls, 4);

  await hybrid.terminateWorker();
  assert.equal(elkTerminated, 1);
});

test("hybrid engine recovers from crashed worker and cleans listeners on dispose", async () => {
  let spawns = 0;
  let lastWorker = null;
  const dense = makeDenseFlat(65);
  const hybrid = createHybridLayoutEngine({
    wasmBytes,
    elkEngine: { async layout(g) { return { ...g, via: "fb" }; } },
    workerFactory: () => {
      const idx = ++spawns;
      lastWorker = makeFakeWorker((msg, emit) => {
        if (msg.type === "init") {
          queueMicrotask(() => emit("message", { data: { id: msg.id, ok: true, imports: [] } }));
        } else if (idx === 1) {
          queueMicrotask(() => emit("error", new Error("boom")));
        } else {
          queueMicrotask(() => emit("message", { data: { id: msg.id, ok: true, result: { ...msg.graph, via: "w2" } } }));
        }
      });
      return lastWorker;
    },
  });

  const r1 = await hybrid.layoutWithMeta(dense);
  assert.equal(r1.engine, "elkjs-fallback");
  const r2 = await hybrid.layoutWithMeta(dense);
  assert.equal(r2.engine, "sugiyama-wasm");
  assert.equal(r2.result.via, "w2");
  assert.equal(spawns, 2);

  await hybrid.dispose();
  assert.equal(lastWorker.terminated, true);
  assert.equal(lastWorker.listenerCount("message"), 0);
  assert.equal(lastWorker.listenerCount("error"), 0);
});

test("async workerFactory deduplicates concurrent calls, terminates on dispose, and recovers failed init", async () => {
  const dense = makeDenseFlat(65);

  // 1. Concurrent calls share a single async workerFactory creation
  let spawns = 0;
  let resolveFactory;
  const firstWorker = makeFakeWorker((msg, emit) => {
    if (msg.type === "init") {
      queueMicrotask(() => emit("message", { data: { id: msg.id, ok: true, imports: [] } }));
    } else {
      queueMicrotask(() => emit("message", { data: { id: msg.id, ok: true, result: { ...msg.graph, via: "shared" } } }));
    }
  });
  const sharedHybrid = createHybridLayoutEngine({
    wasmBytes,
    elkEngine: { async layout(g) { return { ...g, via: "fb" }; } },
    workerFactory: () => {
      spawns++;
      return new Promise((resolve) => { resolveFactory = () => resolve(firstWorker); });
    },
  });
  const [a, b] = [sharedHybrid.layoutWithMeta(dense), sharedHybrid.layoutWithMeta(dense)];
  await new Promise((r) => setTimeout(r, 10));
  assert.equal(spawns, 1);
  resolveFactory();
  const [ra, rb] = await Promise.all([a, b]);
  assert.equal(ra.engine, "sugiyama-wasm");
  assert.equal(rb.engine, "sugiyama-wasm");
  assert.equal(spawns, 1);
  await sharedHybrid.dispose();

  // 2. dispose() during async workerFactory terminates late worker & rejects without elkjs fallback
  let lateWorker;
  let elkCalls = 0;
  let resolveLate;
  const disposeRace = createHybridLayoutEngine({
    wasmBytes,
    elkEngine: { async layout(g) { elkCalls++; return g; } },
    workerFactory: () =>
      new Promise((resolve) => {
        resolveLate = () => {
          lateWorker = makeFakeWorker(() => {});
          resolve(lateWorker);
        };
      }),
  });
  const raceCall = disposeRace.layoutWithMeta(dense);
  await new Promise((r) => setTimeout(r, 10));
  await disposeRace.dispose();
  resolveLate();
  await assert.rejects(() => raceCall, /disposed/);
  assert.equal(lateWorker.terminated, true);
  assert.equal(elkCalls, 0);

  // 3. Failed worker init reply ({ ok: false }) terminates worker, falls back, and retries fresh worker
  let initSpawns = 0;
  const workers = [];
  const initRetry = createHybridLayoutEngine({
    wasmBytes,
    elkEngine: { async layout(g) { return { ...g, via: "init-fb" }; } },
    workerFactory: () => {
      const idx = ++initSpawns;
      const w = makeFakeWorker((msg, emit) => {
        if (msg.type === "init") {
          if (idx === 1) {
            queueMicrotask(() => emit("message", { data: { id: msg.id, ok: false, error: "bad init" } }));
          } else {
            queueMicrotask(() => emit("message", { data: { id: msg.id, ok: true, imports: [] } }));
          }
        } else {
          queueMicrotask(() => emit("message", { data: { id: msg.id, ok: true, result: { ...msg.graph, via: "w2" } } }));
        }
      });
      workers.push(w);
      return w;
    },
  });
  const ir1 = await initRetry.layoutWithMeta(dense);
  assert.equal(ir1.engine, "elkjs-fallback");
  assert.equal(workers[0].terminated, true);
  const ir2 = await initRetry.layoutWithMeta(dense);
  assert.equal(ir2.engine, "sugiyama-wasm");
  assert.equal(ir2.result.via, "w2");
  assert.equal(initSpawns, 2);
  await initRetry.dispose();

  // 4. terminateWorker still calls elkEngine.terminateWorker even if worker.terminate() rejects
  let elkTerminated = 0;
  const failTerm = createHybridLayoutEngine({
    wasmBytes,
    elkEngine: { async layout(g) { return g; }, terminateWorker() { elkTerminated++; } },
    workerFactory: () => {
      const w = makeFakeWorker((msg, emit) => {
        if (msg.type === "init") queueMicrotask(() => emit("message", { data: { id: msg.id, ok: true, imports: [] } }));
        else queueMicrotask(() => emit("message", { data: { id: msg.id, ok: true, result: msg.graph } }));
      });
      w.terminate = async () => { throw new Error("term fail"); };
      return w;
    },
  });
  await failTerm.layout(dense);
  await assert.rejects(() => failTerm.terminateWorker(), /term fail/);
  assert.equal(elkTerminated, 1);

  // 5. Lazy wasmBytes loader retries after transient rejection
  let loads = 0;
  const retryBytes = createHybridLayoutEngine({
    wasmBytes: async () => {
      loads++;
      if (loads === 1) throw new Error("transient");
      return wasmBytes;
    },
    elkEngine: { async layout(g) { return { ...g, via: "fb" }; } },
  });
  assert.equal((await retryBytes.layoutWithMeta(dense)).engine, "elkjs-fallback");
  assert.equal((await retryBytes.layoutWithMeta(dense)).engine, "sugiyama-wasm");
  assert.equal(loads, 2);

  // 6. Non-function workerFactory rejected with TypeError
  assert.throws(
    () => createHybridLayoutEngine({ wasmBytes, elkEngine: { async layout(g) { return g; } }, workerFactory: {} }),
    TypeError,
  );

  // 7. Coalesced concurrent dispose() awaits the same termination promise
  let termCalls = 0;
  let resolveTerm;
  const coalHybrid = createHybridLayoutEngine({
    wasmBytes,
    elkEngine: { async layout(g) { return g; } },
    workerFactory: () => {
      const w = makeFakeWorker((msg, emit) => {
        if (msg.type === "init") queueMicrotask(() => emit("message", { data: { id: msg.id, ok: true, imports: [] } }));
        else queueMicrotask(() => emit("message", { data: { id: msg.id, ok: true, result: msg.graph } }));
      });
      w.terminate = () => {
        termCalls++;
        return new Promise((r) => { resolveTerm = r; });
      };
      return w;
    },
  });
  await coalHybrid.layout(dense);
  const d1 = coalHybrid.dispose();
  const d2 = coalHybrid.dispose();
  assert.equal(d1, d2);
  assert.equal(termCalls, 1);
  resolveTerm();
  await Promise.all([d1, d2]);

  // 8. Synchronous error emitted during init postMessage avoids TDZ and recovers cleanly
  let syncSpawns = 0;
  const syncCrash = createHybridLayoutEngine({
    wasmBytes,
    elkEngine: { async layout(g) { return { ...g, via: "sync-fb" }; } },
    workerFactory: () => {
      const idx = ++syncSpawns;
      return makeFakeWorker((msg, emit) => {
        if (idx === 1 && msg.type === "init") emit("error", new Error("sync boom"));
        else if (msg.type === "init") queueMicrotask(() => emit("message", { data: { id: msg.id, ok: true, imports: [] } }));
        else queueMicrotask(() => emit("message", { data: { id: msg.id, ok: true, result: { ...msg.graph, via: "sync-w2" } } }));
      });
    },
  });
  assert.equal((await syncCrash.layoutWithMeta(dense)).engine, "elkjs-fallback");
  assert.equal((await syncCrash.layoutWithMeta(dense)).result.via, "sync-w2");
  assert.equal(syncSpawns, 2);
  await syncCrash.dispose();
});
