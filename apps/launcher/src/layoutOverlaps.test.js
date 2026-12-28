// Regression checks for launcher layout overlaps (#1224).
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

const read = (name) => readFileSync(new URL(name, import.meta.url), "utf8");

test("activity.css gives .day-log a non-collapsed height at max-width 1100px", () => {
  const css = read("./activity.css");
  const block = /@media\s*\(\s*max-width:\s*1100px\s*\)\s*\{([\s\S]*?)\n\}/.exec(css)?.[1] ?? "";
  assert.match(block, /\.day-log\s*\{[^}]*height:\s*auto;/);
  assert.match(block, /\.day-log\s*\{[^}]*min-height:\s*360px;/);
  assert.match(block, /\.day-log\s*\{[^}]*max-height:/);
});

test("IndexOffer wraps its repo list in <Scroll compact className=\"picker-list\">", () => {
  const jsx = read("./IndexOffer.jsx");
  assert.match(jsx, /import\s*\{[^}]*\bScroll\b[^}]*\}\s*from\s*"\.\/ui\.jsx"/);
  assert.match(jsx, /<Scroll\s+compact\s+className="picker-list">/);
  assert.match(jsx, /<\/Scroll>/);
});

test("base.css defines the standalone .bad text-color utility class", () => {
  const css = read("./base.css");
  assert.match(css, /^\.bad\s*\{\s*color:\s*var\(--bad\);\s*\}/m);
});

test("library.css collapses .docs.used rows at container max-width 1020px", () => {
  const css = read("./library.css");
  assert.match(css, /@container\s+viewport\s*\(\s*max-width:\s*1020px\s*\)/);
  assert.doesNotMatch(css, /@container\s+viewport\s*\(\s*max-width:\s*960px\s*\)/);
});
