import assert from "node:assert/strict";
import test from "node:test";
import { fixtures } from "./fixtures.js";
import {
  MAX_MEMORY_TEXT_LEN,
  PALETTE_SHORTCUT_LABEL,
  detectCapturePrefix,
  filterQuickActions,
  flattenFindResults,
  formatResultCopy,
  formatShortcut,
  moveSelection,
  parseCaptureInput,
  parsePaletteParams,
} from "./palette.js";

test("formatShortcut normalizes array and string shortcut tokens", () => {
  assert.equal(formatShortcut(), "Ctrl+Shift+Space");
  assert.equal(PALETTE_SHORTCUT_LABEL, "Ctrl+Shift+Space");
  assert.equal(formatShortcut(["Ctrl", "Shift", "Space"]), "Ctrl+Shift+Space");
  assert.equal(formatShortcut(" Ctrl + Shift + Space "), "Ctrl+Shift+Space");
});

test("detectCapturePrefix recognizes > remember, >, /remember, and + prefixes", () => {
  assert.deepEqual(detectCapturePrefix("> remember keep cursor pagination"), {
    matched: true,
    rest: "keep cursor pagination",
  });
  assert.deepEqual(detectCapturePrefix("> remember"), { matched: true, rest: "" });
  assert.deepEqual(detectCapturePrefix("> use advisory locks"), { matched: true, rest: "use advisory locks" });
  assert.deepEqual(detectCapturePrefix("/remember prefers small PRs"), {
    matched: true,
    rest: "prefers small PRs",
  });
  assert.deepEqual(detectCapturePrefix("+ staging resets Monday"), { matched: true, rest: "staging resets Monday" });
  assert.deepEqual(detectCapturePrefix("pagination"), { matched: false, rest: "pagination" });
  assert.deepEqual(detectCapturePrefix("a+b"), { matched: false, rest: "a+b" });
});

test("parseCaptureInput extracts scope, kind, tags, and validates bounds", () => {
  const known = ["atlas-api", "harbor-web"];
  const basic = parseCaptureInput("Always run clippy before PR", {
    defaultScope: "global",
    defaultKind: "preference",
    knownScopes: known,
  });
  assert.equal(basic.valid, true);
  assert.equal(basic.scope, "global");
  assert.equal(basic.kind, "preference");
  assert.equal(basic.text, "Always run clippy before PR");
  assert.deepEqual(basic.tags, []);

  const rich = parseCaptureInput("fix: @atlas-api Migrations use advisory locks #db #ops", {
    defaultScope: "global",
    defaultKind: "fact",
    knownScopes: known,
  });
  assert.equal(rich.valid, true);
  assert.equal(rich.kind, "fix");
  assert.equal(rich.scope, "atlas-api");
  assert.equal(rich.text, "Migrations use advisory locks");
  assert.deepEqual(rich.tags, ["db", "ops"]);

  const prefAlias = parseCaptureInput("> remember pref: @global Keep diffs small #review", {
    defaultScope: "atlas-api",
    defaultKind: "fact",
    knownScopes: known,
  });
  assert.equal(prefAlias.valid, true);
  assert.equal(prefAlias.kind, "preference");
  assert.equal(prefAlias.scope, "global");
  assert.equal(prefAlias.text, "Keep diffs small");
  assert.deepEqual(prefAlias.tags, ["review"]);

  const empty = parseCaptureInput("   @atlas-api #db  ", { knownScopes: known });
  assert.equal(empty.valid, false);
  assert.ok(empty.error);

  const tooLong = parseCaptureInput("x".repeat(MAX_MEMORY_TEXT_LEN + 1));
  assert.equal(tooLong.valid, false);
  assert.match(tooLong.error, /2000/);
});

test("flattenFindResults flattens fixtures and filters by product", () => {
  const sample = fixtures.ok["find --"];
  const all = flattenFindResults(sample, "all");
  assert.equal(all.counts.all, 3);
  assert.equal(all.counts.memory, 2);
  assert.equal(all.counts.library, 1);
  assert.equal(all.counts.code, 0);
  assert.equal(all.items.length, 3);
  assert.equal(all.items[0].product, "memory");
  assert.equal(all.items[0].memoryId, 17);
  assert.equal(all.items[2].product, "library");
  assert.equal(all.items[2].route, "library");

  const onlyLib = flattenFindResults(sample, "library");
  assert.equal(onlyLib.items.length, 1);
  assert.equal(onlyLib.items[0].title, "Pagination");
  assert.equal(onlyLib.counts.all, 3);
});

test("moveSelection wraps smoothly and handles empty lists", () => {
  assert.equal(moveSelection(0, 1, 0), -1);
  assert.equal(moveSelection(-1, 1, 3), 0);
  assert.equal(moveSelection(-1, -1, 3), 2);
  assert.equal(moveSelection(0, -1, 3), 2);
  assert.equal(moveSelection(2, 1, 3), 0);
  assert.equal(moveSelection(1, 1, 3), 2);
});

test("formatResultCopy formats memory, library, and code items cleanly", () => {
  assert.equal(
    formatResultCopy({ product: "memory", title: "Cursor pagination only.", detail: "fact · atlas-api" }),
    "Cursor pagination only.",
  );
  assert.equal(
    formatResultCopy({ product: "library", title: "Pagination", detail: "docs/api.md:84", snippet: "Pass cursor." }),
    "Pagination\ndocs/api.md:84\nPass cursor.",
  );
  assert.equal(
    formatResultCopy({ product: "code", title: "function fetch_page", detail: "src/pages.rs:41", snippet: "pub fn fetch_page()" }),
    "src/pages.rs:41\npub fn fetch_page()",
  );
});

test("filterQuickActions and parsePaletteParams cover starter actions and URL params", () => {
  assert.ok(filterQuickActions("").length >= 5);
  assert.equal(filterQuickActions("capture")[0].action, "capture");
  assert.deepEqual(parsePaletteParams("?mock=1&mode=capture&q=note&filter=memory", ""), {
    mode: "capture",
    query: "note",
    filter: "memory",
  });
  assert.deepEqual(parsePaletteParams("", "#/palette?mock=1&q=pagination&filter=bogus"), {
    mode: "search",
    query: "pagination",
    filter: "all",
  });
});
