import assert from "node:assert/strict";
import test from "node:test";
import { UPDATE_CHECK_EVENT, announceUpdateCheck, autoCheckOn, checkFailed, idleUpdateTip, updateCheckToast } from "./updateCheck.js";

test("automatic checks are on unless the option says false", () => {
  assert.equal(autoCheckOn({ value: true }), true);
  assert.equal(autoCheckOn({ value: false }), false);
  assert.equal(autoCheckOn(undefined), true);
  assert.equal(autoCheckOn(null), true);
  assert.equal(autoCheckOn({}), true);
});

test("idle tooltip names the off state", () => {
  assert.equal(idleUpdateTip("0.1.0", true), "Check for updates · 0.1.0");
  assert.equal(idleUpdateTip("0.1.0", false), "Check for updates (automatic checks off) · 0.1.0");
});

test("toast texts", () => {
  assert.equal(updateCheckToast(true), "Automatic update checks on");
  assert.match(updateCheckToast(false), /off: use the update button/);
});

test("announce dispatches the event with the value", () => {
  const seen = [];
  const target = new EventTarget();
  target.addEventListener(UPDATE_CHECK_EVENT, (e) => seen.push(e.detail.value));
  announceUpdateCheck(false, target);
  announceUpdateCheck(true, target);
  assert.deepEqual(seen, [false, true]);
});

test("a failed check keeps a download or install, and reports an error otherwise (#632)", () => {
  for (const state of ["downloading", "ready", "installing"]) {
    const x = { state, version: "1.2.3" };
    assert.equal(checkFailed(x, "offline"), x);
  }
  assert.deepEqual(checkFailed({ state: "current" }, "offline"), { state: "error", error: "offline", retry: "check" });
});
