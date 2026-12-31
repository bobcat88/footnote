import assert from "node:assert/strict";
import { test } from "node:test";
import { ggufRuntimes, matchedBenchmarks, readBenchmark, safeProviderId, trustLabel } from "./gguf.js";
import { classifyCommand } from "./data.js";

test("an older engine without gguf_providers gives null", () => {
  assert.equal(ggufRuntimes({ plugins: [] }), null);
  assert.equal(ggufRuntimes(undefined), null);
  assert.equal(ggufRuntimes({ gguf_providers: { providers: [] } }), null);
});

test("provider ids follow the engine's rule", () => {
  for (const ok of ["gguf-runtime", "acme", "acme_2.1"]) assert.ok(safeProviderId(ok), ok);
  for (const bad of ["", "../x", "a..b", ".x", "-x", "--yes", "A", "a b", "a;b", "a/b", "a$(x)", "a".repeat(129), 3]) {
    assert.ok(!safeProviderId(bad), String(bad));
  }
});

test("a benchmark needs a hardware or OS label and a measured number; missing fields are left out", () => {
  assert.equal(readBenchmark(null), null);
  assert.equal(readBenchmark({ texts_per_second: 42 }), null);
  assert.equal(readBenchmark({ hardware: "RTX" }), null);
  const b = readBenchmark({ hardware: "RTX", cold_load_ms: 812.4, peak_rss_mib: "900", cosine_parity: NaN });
  assert.deepEqual(b.metrics, [{ label: "Cold load", value: "812.4 ms" }]);
});

test("runs on other hardware are not put side by side", () => {
  const run = (hardware) => ({ hardware, os: "Linux", cold_load_ms: 1 });
  const out = matchedBenchmarks([
    { id: "gguf-runtime", default: true, benchmark: null },
    { id: "a", active: true, benchmark: run("RTX") },
    { id: "b", benchmark: run("CPU") },
    { id: "c", benchmark: run("RTX") },
  ]);
  assert.deepEqual(out[0], {});
  assert.ok(out[1].bench && out[3].bench);
  assert.deepEqual(out[2], { other: "CPU · Linux" });
});

test("trust labels", () => {
  assert.match(trustLabel({ default: true }), /llama\.cpp/);
  assert.match(trustLabel({ trust: "publisher" }), /publisher key/);
  assert.equal(trustLabel({}), "Trust not reported");
});

test("switching a runtime is a mutation that also drops the models cache", () => {
  for (const args of [["plugins", "select", "acme"], ["plugins", "reset"]]) {
    const spec = classifyCommand(args);
    assert.equal(spec.kind, "mutation");
    assert.ok(spec.domains.includes("models") && spec.domains.includes("plugins"));
  }
  assert.equal(classifyCommand(["plugins", "list"]).kind, "read");
});
