import { describe, it, after } from "node:test";
import assert from "node:assert/strict";
import { fileURLToPath } from "node:url";
import { createServer } from "vite";

const root = fileURLToPath(new URL("../..", import.meta.url));
const server = await createServer({ root, server: { middlewareMode: true }, appType: "custom" });
after(() => server.close());
const { createEffortWriter } = await server.ssrLoadModule("/src/Library.jsx");
const { createPickerSession } = await server.ssrLoadModule("/src/FolderBrowser.jsx");

function deferred() {
  let resolve, reject;
  const promise = new Promise((ok, fail) => { resolve = ok; reject = fail; });
  return { promise, resolve, reject };
}

describe("CPU effort writes", () => {
  it("serializes rapid choices and keeps the final persisted selection", async () => {
    const first = deferred();
    const second = deferred();
    const calls = [];
    let shown = "medium", persisted = "medium";
    const writer = createEffortWriter((value) => {
      calls.push(value);
      return (value === "low" ? first.promise : second.promise).then(() => { persisted = value; });
    }, (value) => { shown = value; }, () => {});
    const low = writer.select("low", "medium");
    const high = writer.select("high", "medium");
    assert.equal(shown, "high");
    assert.deepEqual(calls, ["low"]);
    second.resolve();
    first.resolve();
    await Promise.all([low, high]);
    assert.deepEqual(calls, ["low", "high"]);
    assert.deepEqual([shown, persisted], ["high", "high"]);
  });

  it("does not roll a later choice back when the earlier write fails", async () => {
    const first = deferred();
    const second = deferred();
    let shown = "medium";
    const writer = createEffortWriter((value) => value === "low" ? first.promise : second.promise,
      (value) => { shown = value; }, () => {});
    const low = writer.select("low", "medium");
    const high = writer.select("high", "medium");
    first.reject(new Error("failed"));
    await low;
    assert.equal(shown, "high");
    second.resolve();
    await high;
    assert.equal(shown, "high");
  });

  it("restores the last successful value when the latest write fails", async () => {
    let shown = "medium";
    const writer = createEffortWriter(async (value) => {
      if (value === "high") throw new Error("failed");
    }, (value) => { shown = value; }, () => {});
    await writer.select("low", "medium");
    await writer.select("high", "low");
    assert.equal(shown, "low");
  });
});

describe("folder picker sessions", () => {
  for (const outcome of ["resolve", "reject"]) {
    it(`ignores a dismissed session's deferred ${outcome}`, async () => {
      const session = createPickerSession();
      const task = deferred();
      let closed = false, error = null, busy = true;
      session.reset();
      const run = session.run(() => task.promise, () => { closed = true; }, (e) => { error = e; }, () => { busy = false; });
      session.reset(); // dismiss
      session.reset(); // reopen
      if (outcome === "resolve") task.resolve();
      else task.reject(new Error("old error"));
      await run;
      assert.deepEqual({ closed, error, busy }, { closed: false, error: null, busy: true });
    });
  }
});
