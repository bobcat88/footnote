import { test } from "node:test";
import assert from "node:assert/strict";
import { modelCards } from "./models.js";

const catalogue = [
  { name: "minilm", installed: false, license: "Apache-2.0", role: "earlier model, tests and comparison" },
  { name: "jina-v5-nano", installed: false, license: "CC-BY-NC-4.0 (no commercial use)", role: "French or mixed corpora, opt-in" },
  { name: "gte-small", installed: true, used_by_memory: true, license: "MIT", role: "default pair, English half" },
  { name: "bekko-a8m", installed: true, used_by_memory: true, license: "MIT", role: "default pair, multilingual half" },
  { name: "e5-small", installed: false, license: "MIT", role: "earlier model, tests and comparison" },
];

test("cards show only curated and installed models, active models first, with no dead-end candidates", () => {
  const cards = modelCards(catalogue);
  assert.deepEqual(cards.map((c) => c.name), ["gte-small", "bekko-a8m", "jina-v5-nano"]);
  for (const c of cards) {
    assert.equal("facts" in c, false, `${c.name} should not embed benchmark stats`);
    assert.equal(typeof c.tag, "string");
    assert.equal(typeof c.gguf, "boolean");
    assert.equal(typeof c.role, "string");
    assert.equal(typeof c.license, "string");
  }
  assert.equal(cards.find((c) => c.name === "jina-v5-nano").gguf, true);
  assert.equal(cards.find((c) => c.name === "bekko-a8m").gguf, false);
});

test("already-installed legacy models and custom imported GGUFs stay visible after curated options", () => {
  const cards = modelCards([
    ...catalogue.map((m) => (m.name === "minilm" ? { ...m, installed: true } : m)),
    { name: "my-embed", installed: true, imported: true, family: null, license: "apache-2.0" },
  ]);
  assert.deepEqual(cards.map((c) => c.name), ["gte-small", "bekko-a8m", "jina-v5-nano", "minilm", "my-embed"]);
  const custom = cards.find((c) => c.name === "my-embed");
  assert.equal(custom.gguf, true);
  assert.equal(custom.role, "Imported GGUF");
  assert.equal(custom.tag, null);
});

test("an active imported GGUF sorts first", () => {
  const cards = modelCards([
    { name: "bekko-a8m", installed: true, used_by_memory: false, license: "MIT", role: "default pair, multilingual half" },
    { name: "custom-gguf", installed: true, imported: true, used_by_memory: true, license: null },
  ]);
  assert.deepEqual(cards.map((c) => c.name), ["custom-gguf", "bekko-a8m"]);
});
