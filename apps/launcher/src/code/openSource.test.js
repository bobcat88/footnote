import { describe, it } from "node:test";
import assert from "node:assert/strict";
import { defaultOpenSource, openOrCopySource } from "./openSource.js";

describe("openSource", () => {
  it("defaultOpenSource returns fallback_copy when outside Tauri", async () => {
    const res = await defaultOpenSource({ root: "/repo", path: "src/lib.rs", line: 42 });
    assert.equal(res.opened, false);
    assert.equal(res.fallback_copy, true);
    assert.equal(res.reference, "src/lib.rs:42");
  });

  it("openOrCopySource reports opened reference on success", async () => {
    const notices = [];
    const res = await openOrCopySource({
      root: "/repo",
      path: "src/main.rs",
      line: 10,
      openSource: async () => ({ opened: true, reference: "src/main.rs:10" }),
      onNotice: (msg) => notices.push(msg),
    });
    assert.equal(res.opened, true);
    assert.deepEqual(notices, ["Opened src/main.rs:10"]);
  });

  it("openOrCopySource falls back cleanly when openSource throws", async () => {
    const notices = [];
    const res = await openOrCopySource({
      root: "/repo",
      path: "src/main.rs",
      line: 0,
      openSource: async () => {
        throw new Error("editor crashed");
      },
      onNotice: (msg) => notices.push(msg),
    });
    assert.equal(res.opened, false);
    assert.equal(res.reference, "src/main.rs");
    assert.match(notices[0], /editor crashed — copied src\/main\.rs/);
  });
});
