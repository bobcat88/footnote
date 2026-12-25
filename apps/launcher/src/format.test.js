// npm test
import { test } from "node:test";
import assert from "node:assert/strict";
import { clip, compactNum, formatBytes, formatUsd, nameOf, shortDate, sumTokens, tokens, usd } from "./format.js";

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

test("usd formats dollars with at most two decimals", () => {
  assert.equal(usd.format(0), "$0.00");
  assert.equal(usd.format(1234.5), "$1,234.50");
  assert.equal(usd.format(0.125), "$0.13");
});

test("formatUsd guards non-finite values with a dash fallback", () => {
  assert.equal(formatUsd(0), "$0.00");
  assert.equal(formatUsd(234.6), "$234.60");
  assert.equal(formatUsd(Number.NaN), "–");
  assert.equal(formatUsd(Number.POSITIVE_INFINITY), "–");
  assert.equal(formatUsd(undefined), "–");
  assert.equal(formatUsd(null), "–");
  assert.equal(formatUsd("12"), "–");
});

test("tokens keeps small counts exact and suffixes k, M and B", () => {
  assert.equal(tokens(0), "0");
  assert.equal(tokens(999), "999");
  assert.equal(tokens(1500), "1.5k");
  assert.equal(tokens(2_340_000), "2.3M");
  assert.equal(tokens(1_234_000_000), "1.23B");
});

test("clip cuts on a word with an ellipsis and passes short text through", () => {
  assert.equal(clip("short", 10), "short");
  assert.equal(clip(null, 10), "");
  assert.equal(clip("one two three four", 15), "one two three…");
  assert.equal(clip("abcdefghijklmnop", 5), "abcde…");
  assert.equal(clip("alpha beta, gamma", 11), "alpha beta…");
});

test("nameOf takes the first sentence or line and tolerates null", () => {
  assert.equal(nameOf(null), "");
  assert.equal(nameOf(undefined), "");
  assert.equal(nameOf("First sentence. Second one."), "First sentence.");
  assert.equal(nameOf("Is it? Yes."), "Is it?");
  assert.equal(nameOf("Line one\nLine two"), "Line one");
  assert.equal(nameOf("word ".repeat(40)).length <= 141, true);
  assert.ok(nameOf("word ".repeat(40)).endsWith("…"));
});

test("formatBytes formats SI byte sizes and returns dash for invalid values", () => {
  assert.equal(formatBytes(44_000_000), "44 MB");
  assert.equal(formatBytes(950_000), "950 KB");
  assert.equal(formatBytes(1_500_000_000), "1.5 GB");
  assert.equal(formatBytes(12), "12 B");
  assert.equal(formatBytes(null), "–");
});

test("sumTokens totals all token buckets and handles nullish rows", () => {
  assert.equal(sumTokens(null), 0);
  assert.equal(sumTokens({ input: 10, output: 5, cache_read: 20, cache_write_5m: 3, cache_write_1h: 2 }), 40);
});

test("shortDate formats dates with the shared month names", () => {
  assert.equal(shortDate("2026-11-16"), "16 Nov");
  assert.equal(shortDate("2026-01-01"), "1 Jan");
});
