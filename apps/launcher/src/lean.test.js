import { test } from "node:test";
import assert from "node:assert/strict";
import {
  leanCommandsForPictoClick,
  leanCommandsForTier,
  leanCommandsForToggle,
  leanView,
  nextLeanTier,
} from "./lean.js";

const opts = (rules = {}, prose = {}) => ({
  options: [
    { key: "memory.lean_rules", default: false, value: false, locked: false, ...rules },
    { key: "memory.lean_prose", default: "lite", value: "lite", locked: false, choices: ["off", "lite", "full", "ultra"], ...prose },
  ],
});

test("leanView defaults to Off with 0 active bars and lite fallback tier", () => {
  const v = leanView(opts({ value: false }, { value: "unexpected" }));
  assert.equal(v.supported, true);
  assert.equal(v.enabled, false);
  assert.equal(v.prose, "lite");
  assert.equal(v.activeBars, 0);
  assert.equal(v.stateKey, "off");
  assert.equal(v.stateLabel, "Off");
  assert.equal(v.locked, false);
});

test("leanView maps all five states and bar counts cleanly", () => {
  const cases = [
    [false, "full", "off", "Off", 0],
    [true, "off", "code", "Code only", 1],
    [true, "lite", "lite", "Lite (default)", 2],
    [true, "full", "full", "Full", 3],
    [true, "ultra", "ultra", "Ultra", 4],
  ];
  for (const [enabled, prose, key, label, bars] of cases) {
    const v = leanView(opts({ value: enabled }, { value: prose }));
    assert.equal(v.stateKey, key);
    assert.equal(v.stateLabel, label);
    assert.equal(v.activeBars, bars);
    assert.equal(v.tier.value, prose);
  }
});

test("leanCommandsForToggle only sets memory.lean_rules so first enable keeps lite default", () => {
  assert.deepEqual(leanCommandsForToggle(true), [["config", "set", "memory.lean_rules", "true"]]);
  assert.deepEqual(leanCommandsForToggle(false), [["config", "set", "memory.lean_rules", "false"]]);
});

test("nextLeanTier and leanCommandsForPictoClick cycle cleanly and preserve Lite fallback", () => {
  assert.equal(nextLeanTier("unexpected", 1), "full");
  assert.equal(nextLeanTier("full", 1), "ultra");
  assert.equal(nextLeanTier("ultra", 1), "off");
  assert.equal(nextLeanTier("off", 1), "lite");
  assert.equal(nextLeanTier("lite", 1), "full");
  assert.equal(nextLeanTier("off", -1), "ultra");

  assert.deepEqual(
    leanCommandsForPictoClick(leanView(opts({ value: false }, { value: "full" }))),
    [["config", "set", "memory.lean_rules", "true"]],
  );
  assert.deepEqual(
    leanCommandsForPictoClick(leanView(opts({ value: true }, { value: "full" }))),
    [["config", "set", "memory.lean_prose", "ultra"]],
  );
  assert.deepEqual(
    leanCommandsForPictoClick(leanView(opts({ value: true }, { value: "ultra" }))),
    [["config", "set", "memory.lean_prose", "off"]],
  );
  assert.deepEqual(
    leanCommandsForPictoClick(leanView(opts({ value: true }, { value: "off" })), -1),
    [["config", "set", "memory.lean_prose", "ultra"]],
  );
});

test("leanCommandsForTier validates tier values and commands", () => {
  assert.deepEqual(leanCommandsForTier("lite", true), [["config", "set", "memory.lean_prose", "lite"]]);
  assert.deepEqual(leanCommandsForTier("off", false), [
    ["config", "set", "memory.lean_prose", "off"],
    ["config", "set", "memory.lean_rules", "true"],
  ]);
  assert.throws(() => leanCommandsForTier("turbo", true), /Invalid Lean B prose tier/);
});

test("leanView marks locked when either lean_rules or lean_prose is policy-locked", () => {
  const byRules = leanView(opts({ value: false, locked: true, reason: "rules locked" }, {}));
  assert.equal(byRules.locked, true);
  assert.equal(byRules.policyReason, "rules locked");

  const byProse = leanView(opts({ value: true }, { value: "off", locked: true, reason: "prose locked" }));
  assert.equal(byProse.locked, true);
  assert.equal(byProse.activeBars, 1);
  assert.equal(byProse.stateLabel, "Code only");
  assert.equal(byProse.policyReason, "prose locked");

  const byBoth = leanView(opts({ locked: true, reason: "policy A" }, { locked: true, reason: "policy B" }));
  assert.equal(byBoth.locked, true);
  assert.equal(byBoth.policyReason, "policy A");
});

test("leanView marks unsupported when options are missing from an older engine", () => {
  const v = leanView({ options: [{ key: "memory.enabled", value: true }] });
  assert.equal(v.supported, false);
});
