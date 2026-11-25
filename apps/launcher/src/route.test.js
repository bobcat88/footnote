import assert from "node:assert/strict";
import test from "node:test";
import {
  LAST_ROUTE_KEY,
  formatRoute,
  loadLastRoute,
  parseExplicitRoute,
  parseRoute,
  resolveInitialRoute,
  saveLastRoute,
} from "./route.js";

const SCREENS = {
  overview: {},
  memory: {},
  library: {},
  code: {},
  usage: {},
};

test("parseExplicitRoute returns null for empty or unknown hash", () => {
  assert.equal(parseExplicitRoute("", SCREENS), null);
  assert.equal(parseExplicitRoute("#/", SCREENS), null);
  assert.equal(parseExplicitRoute("#/unknown", SCREENS), null);
  assert.deepEqual(parseExplicitRoute("#/code/symbol?mock=1", SCREENS), ["code", "symbol"]);
});

test("parseRoute defaults to overview when hash is empty or unknown", () => {
  assert.deepEqual(parseRoute("", SCREENS), ["overview"]);
  assert.deepEqual(parseRoute("#/missing", SCREENS), ["overview"]);
  assert.deepEqual(parseRoute("#/memory", SCREENS), ["memory"]);
});

test("resolveInitialRoute prefers explicit hash over saved route, then falls back to saved route", () => {
  assert.deepEqual(resolveInitialRoute("#/usage", "memory", SCREENS), ["usage"]);
  assert.deepEqual(resolveInitialRoute("", "memory", SCREENS), ["memory"]);
  assert.deepEqual(resolveInitialRoute("#/", "code/symbol", SCREENS), ["code", "symbol"]);
  assert.deepEqual(resolveInitialRoute("", "unknown", SCREENS), ["overview"]);
});

test("saveLastRoute and loadLastRoute round-trip and ignore storage errors", () => {
  const map = new Map();
  const storage = {
    getItem: (k) => map.get(k) ?? null,
    setItem: (k, v) => map.set(k, v),
  };
  saveLastRoute(formatRoute("code", "layers"), storage);
  assert.equal(map.get(LAST_ROUTE_KEY), "code/layers");
  assert.equal(loadLastRoute(storage), "code/layers");

  const broken = {
    getItem() { throw new Error("denied"); },
    setItem() { throw new Error("denied"); },
  };
  saveLastRoute("memory", broken);
  assert.equal(loadLastRoute(broken), null);
});
