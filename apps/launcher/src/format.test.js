// npm test
import { test } from "node:test";
import assert from "node:assert/strict";
import { compactNum } from "./format.js";

test("compactNum keeps non-numbers as dash and small counts exact", () => {
  assert.equal(compactNum(undefined), "–");
  assert.equal(compactNum(null), "–");
  assert.equal(compactNum(Number.NaN), "–");
  assert.equal(compactNum(0), "0");
  assert.equal(compactNum(807), "807");
  assert.equal(compactNum(1397), "1,397");
  assert.equal(compactNum(9999), "9,999");
});

test("compactNum compacts counts at or above threshold into K, M, and B", () => {
  assert.equal(compactNum(10_000), "10K");
  assert.equal(compactNum(15_804), "15.8K");
  assert.equal(compactNum(99_950), "100K");
  assert.equal(compactNum(125_400), "125K");
  assert.equal(compactNum(999_950), "1M");
  assert.equal(compactNum(1_250_000), "1.3M");
  assert.equal(compactNum(1_000_000_000), "1B");
});

test("compactNum supports custom compact thresholds for narrow badges", () => {
  assert.equal(compactNum(999, 1000), "999");
  assert.equal(compactNum(1139, 1000), "1.1K");
  assert.equal(compactNum(-15_804), "−15.8K");
});
