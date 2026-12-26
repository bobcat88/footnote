/**
 * Browser-only Dedicated Web Worker entrypoint for the zero-import Rust-to-WASM flat layout engine.
 */

import { initSugiyama } from "./sugiyama.js";

export function createSugiyamaWorkerHandler(init = initSugiyama) {
  let enginePromise = null;

  return async function handleMessage(msg, post) {
    const { id, type } = msg ?? {};
    try {
      if (type === "init") {
        const hasDigest = msg.expectedSha256 !== null && msg.expectedSha256 !== undefined;
        const opts = hasDigest ? { expectedSha256: msg.expectedSha256 } : undefined;
        let nextPromise;
        try {
          nextPromise = Promise.resolve(init(msg.wasmBytes, opts));
        } catch (err) {
          nextPromise = Promise.reject(err);
        }
        enginePromise = nextPromise;
        const eng = await nextPromise;
        post({ id, ok: true, imports: eng.imports });
        return;
      }
      if (type === "layout") {
        if (!enginePromise) {
          throw new Error("sugiyama worker not initialized; send { type: 'init', wasmBytes } first");
        }
        const eng = await enginePromise;
        const result = eng.elkLayout(msg.graph);
        post({ id, ok: true, result });
        return;
      }
      throw new Error(`unknown worker message type: ${String(type)}`);
    } catch (err) {
      post({ id, ok: false, error: err instanceof Error ? err.message : String(err) });
    }
  };
}

const handleMessage = createSugiyamaWorkerHandler();

if (
  typeof globalThis.addEventListener === "function" &&
  typeof globalThis.postMessage === "function" &&
  typeof globalThis.document === "undefined"
) {
  globalThis.addEventListener("message", (event) => {
    handleMessage(event.data, (reply) => globalThis.postMessage(reply));
  });
}
