/**
 * Hybrid layout engine for CodeMap.
 *
 * - Default flag (`footnote.codemap.fastFlatLayout`) is ON; explicit `"off"`, `"0"`, or `"false"`
 *   keeps `elkjs` handling every view with zero WASM fetches.
 * - Compound graphs (child nodes with non-empty `children`) always route directly to `elkEngine`.
 * - Empty `children: []` arrays are treated as flat leaf nodes.
 * - Flat graphs meeting size thresholds run in the zero-import Rust-to-WASM flat Sugiyama engine
 *   (optionally inside a Dedicated Web Worker) with pinned SHA-256 verification and automatic
 *   fallback to `elkEngine` on any error.
 */

import { initSugiyama } from "./sugiyama.js";

export const FAST_FLAT_LAYOUT_KEY = "footnote.codemap.fastFlatLayout";

// Zero-import wasm-size build of the flat Sugiyama engine (41,047 B gz9, 109,953 B raw).
export const SUGIYAMA_WASM_SHA256 = "9314d8b43b1773bc70ce994714057ecb087794f8861175ff65478eff8e294ffc";

const defaultStorage = () => (typeof localStorage === "undefined" ? null : localStorage);

/** Read the fast flat layout preference (defaults to `true`; explicit `"off"`/`"0"`/`"false"` opts out). */
export function loadFastFlatLayout(storage = defaultStorage()) {
  try {
    const raw = storage?.getItem?.(FAST_FLAT_LAYOUT_KEY);
    if (raw === null || raw === undefined) return true;
    const norm = String(raw).trim().toLowerCase();
    return !(norm === "off" || norm === "0" || norm === "false");
  } catch {
    // ignore: storage may be unavailable or denied in restricted webviews
    return true;
  }
}

/** Persist the fast flat layout preference and return the normalized boolean. */
export function saveFastFlatLayout(enabled, storage = defaultStorage()) {
  const next = Boolean(enabled);
  try {
    storage?.setItem?.(FAST_FLAT_LAYOUT_KEY, next ? "on" : "off");
  } catch {
    // ignore: best-effort persistence when storage is unavailable
  }
  return next;
}

/** True if any child node contains non-empty nested `children`. Empty `children: []` stays flat. */
export function hasNestedContainers(graph) {
  const children = graph?.children ?? [];
  for (const c of children) {
    if (Array.isArray(c?.children) && c.children.length > 0) return true;
  }
  return false;
}

function terminateQuietly(worker) {
  if (typeof worker?.terminate === "function") {
    Promise.resolve()
      .then(() => worker.terminate())
      .catch(() => {
        // ignore: best-effort termination of an already-failed or displaced worker
      });
  }
}

function createWorkerClient(worker, wasmBytes, { expectedSha256 = null, onCrash = null } = {}) {
  let nextId = 1;
  let dead = false;
  let disposed = false;
  const pending = new Map();

  const rejectAll = (error) => {
    for (const entry of pending.values()) entry.reject(error);
    pending.clear();
  };

  const detach = () => {
    if (typeof worker.off === "function") {
      worker.off("message", onMessage);
      worker.off("error", onError);
      worker.off("exit", onExit);
    } else if (typeof worker.removeEventListener === "function") {
      worker.removeEventListener("message", onMessage);
      worker.removeEventListener("error", onError);
    }
  };

  const failDead = (error) => {
    if (dead) return;
    dead = true;
    detach();
    rejectAll(error);
    terminateQuietly(worker);
    if (!disposed && typeof onCrash === "function") {
      onCrash();
    }
  };

  const onMessage = (eventOrData) => {
    const data =
      typeof eventOrData === "object" && eventOrData !== null && "data" in eventOrData
        ? eventOrData.data
        : eventOrData;
    const entry = pending.get(data?.id);
    if (!entry) return;
    pending.delete(data.id);
    if (data.ok) entry.resolve(data);
    else entry.reject(new Error(data.error || "worker layout failed"));
  };

  const onError = (err) => {
    const error = err instanceof Error ? err : new Error(String(err?.message ?? err));
    failDead(error);
  };

  const onExit = (code) => {
    if (disposed || dead) return;
    failDead(new Error(`sugiyama worker exited unexpectedly (code ${code})`));
  };

  if (typeof worker.on === "function") {
    worker.on("message", onMessage);
    worker.on("error", onError);
    worker.on("exit", onExit);
  } else if (typeof worker.addEventListener === "function") {
    worker.addEventListener("message", onMessage);
    worker.addEventListener("error", onError);
  } else {
    terminateQuietly(worker);
    throw new TypeError("workerFactory must return a Web Worker or EventEmitter-compatible worker");
  }

  function call(payload) {
    if (disposed) return Promise.reject(new Error("sugiyama worker disposed"));
    if (dead) return Promise.reject(new Error("sugiyama worker crashed"));
    const id = nextId++;
    return new Promise((resolve, reject) => {
      pending.set(id, { resolve, reject });
      try {
        worker.postMessage({ id, ...payload });
      } catch (err) {
        pending.delete(id);
        reject(err instanceof Error ? err : new Error(String(err)));
      }
    });
  }

  const ready = call({
    type: "init",
    wasmBytes,
    ...(expectedSha256 !== null && expectedSha256 !== undefined ? { expectedSha256 } : {}),
  });
  // Tear down and reset the worker if initialization fails so subsequent calls retry cleanly.
  ready.catch((err) => {
    if (!disposed) failDead(err);
  });

  return {
    async layout(graph) {
      await ready;
      const reply = await call({ type: "layout", graph });
      return reply.result;
    },
    async dispose() {
      if (disposed) return;
      disposed = true;
      dead = true;
      detach();
      rejectAll(new Error("sugiyama worker disposed"));
      if (typeof worker.terminate === "function") {
        await worker.terminate();
      }
    },
  };
}

/**
 * Create a hybrid layout engine implementing:
 * `{ layout(graph), layoutWithMeta(graph), stats(), lastEngine, dispose(), terminateWorker() }`.
 */
export function createHybridLayoutEngine({
  wasmBytes,
  expectedSha256 = SUGIYAMA_WASM_SHA256,
  elkEngine,
  flatThresholdNodes = 60,
  flatThresholdEdges = 120,
  preferWasmForAllFlat = false,
  workerFactory = null,
}) {
  if (!elkEngine || typeof elkEngine.layout !== "function") {
    throw new TypeError("elkEngine with async layout(graph) is required");
  }
  if (!wasmBytes) {
    throw new TypeError("wasmBytes is required");
  }
  if (workerFactory !== null && typeof workerFactory !== "function") {
    throw new TypeError("workerFactory must be a function returning a worker");
  }

  let bytesPromise = null;
  let directPromise = null;
  let workerClient = null;
  let workerClientPromise = null;
  let disposePromise = null;
  let disposed = false;
  let lastEngine = null;
  const counts = {
    "sugiyama-wasm": 0,
    "elkjs-compound": 0,
    "elkjs-small-flat": 0,
    "elkjs-fallback": 0,
  };

  async function resolveBytes() {
    if (typeof wasmBytes === "function") {
      if (!bytesPromise) {
        bytesPromise = Promise.resolve()
          .then(() => wasmBytes())
          .then((b) => {
            if (!b) throw new Error("lazy wasmBytes loader returned empty value");
            return b;
          })
          .catch((err) => {
            bytesPromise = null;
            throw err;
          });
      }
      return bytesPromise;
    }
    return wasmBytes;
  }

  function ensureWorkerClient(bytes) {
    if (workerClient) return Promise.resolve(workerClient);
    if (!workerClientPromise) {
      let createdPromise;
      createdPromise = Promise.resolve()
        .then(() => workerFactory())
        .then((worker) => {
          if (disposed) {
            terminateQuietly(worker);
            throw new Error("hybrid layout engine disposed");
          }
          let crashed = false;
          let client = null;
          client = createWorkerClient(worker, bytes, {
            expectedSha256,
            onCrash: () => {
              crashed = true;
              if (client && workerClient === client) workerClient = null;
              if (workerClientPromise === createdPromise) workerClientPromise = null;
            },
          });
          if (disposed) {
            client.dispose().catch(() => {
              // ignore: best-effort cleanup after concurrent dispose
            });
            throw new Error("hybrid layout engine disposed");
          }
          if (crashed) {
            if (workerClientPromise === createdPromise) workerClientPromise = null;
            throw new Error("sugiyama worker crashed during init");
          }
          workerClient = client;
          return client;
        })
        .catch((err) => {
          if (workerClientPromise === createdPromise) workerClientPromise = null;
          throw err;
        });
      workerClientPromise = createdPromise;
    }
    return workerClientPromise;
  }

  async function runWasm(graph) {
    if (disposed) throw new Error("hybrid layout engine disposed");
    const bytes = await resolveBytes();
    if (disposed) throw new Error("hybrid layout engine disposed");
    if (workerFactory) {
      const client = await ensureWorkerClient(bytes);
      if (disposed) throw new Error("hybrid layout engine disposed");
      return client.layout(graph);
    }
    if (!directPromise) {
      const hasDigest = expectedSha256 !== null && expectedSha256 !== undefined;
      const opts = hasDigest ? { expectedSha256 } : undefined;
      directPromise = initSugiyama(bytes, opts).catch((err) => {
        directPromise = null;
        throw err;
      });
    }
    const eng = await directPromise;
    if (disposed) throw new Error("hybrid layout engine disposed");
    return eng.elkLayout(graph);
  }

  function dispose() {
    if (disposePromise) return disposePromise;
    disposed = true;
    const client = workerClient;
    workerClient = null;
    workerClientPromise = null;
    if (!client) {
      disposePromise = Promise.resolve();
      return disposePromise;
    }
    try {
      disposePromise = Promise.resolve(client.dispose());
    } catch (err) {
      disposePromise = Promise.reject(err);
    }
    return disposePromise;
  }

  async function terminateWorker() {
    try {
      await dispose();
    } finally {
      if (typeof elkEngine.terminateWorker === "function") {
        await elkEngine.terminateWorker();
      }
    }
  }

  async function layoutWithMeta(graph) {
    if (hasNestedContainers(graph)) {
      lastEngine = "elkjs-compound";
      counts["elkjs-compound"]++;
      const result = await elkEngine.layout(graph);
      return { result, engine: "elkjs-compound" };
    }
    const n = graph?.children?.length ?? 0;
    const m = graph?.edges?.length ?? 0;
    const useWasm = preferWasmForAllFlat || n >= flatThresholdNodes || m >= flatThresholdEdges;
    if (!useWasm) {
      lastEngine = "elkjs-small-flat";
      counts["elkjs-small-flat"]++;
      const result = await elkEngine.layout(graph);
      return { result, engine: "elkjs-small-flat" };
    }
    try {
      const result = await runWasm(graph);
      lastEngine = "sugiyama-wasm";
      counts["sugiyama-wasm"]++;
      return { result, engine: "sugiyama-wasm" };
    } catch (err) {
      if (disposed) throw err;
      lastEngine = "elkjs-fallback";
      counts["elkjs-fallback"]++;
      const result = await elkEngine.layout(graph);
      return { result, engine: "elkjs-fallback" };
    }
  }

  return {
    get lastEngine() {
      return lastEngine;
    },
    stats() {
      return { ...counts };
    },
    layoutWithMeta,
    async layout(graph) {
      const { result } = await layoutWithMeta(graph);
      return result;
    },
    dispose,
    terminateWorker,
  };
}

async function defaultLoadWasmBytes() {
  const mod = await import("./sugiyama_wasm.wasm?url");
  const url = mod.default ?? mod;
  const resp = await fetch(url);
  if (!resp.ok) {
    throw new Error(`failed to fetch sugiyama_wasm asset (HTTP ${resp.status})`);
  }
  return resp.arrayBuffer();
}

async function defaultWorkerFactory() {
  const mod = await import("./sugiyamaWorker.js?worker");
  const SugiyamaWorker = mod.default ?? mod;
  return new SugiyamaWorker();
}

/**
 * Create the CodeMap layout engine.
 * When `fastFlat` is true (default), wraps `createElkEngine()` in the hybrid engine; when false,
 * returns `createElkEngine()` directly with zero extra imports or fetches.
 */
export function createCodeMapLayoutEngine({
  createElkEngine,
  fastFlat = true,
  workerFactory = defaultWorkerFactory,
  loadWasmBytes = defaultLoadWasmBytes,
  expectedSha256 = SUGIYAMA_WASM_SHA256,
}) {
  const elkEngine = createElkEngine();
  if (!fastFlat) {
    return elkEngine;
  }
  return createHybridLayoutEngine({
    wasmBytes: loadWasmBytes,
    expectedSha256,
    elkEngine,
    workerFactory,
  });
}
