// Library rows rendered to markup (#425): Build index sits just before Trash, names its corpus, and stays focusable when off.
// Needs the launcher's dependencies (`npm ci` in apps/launcher): skipped only when React is not installed. With React
// there, a missing or broken JSX transform (`rolldown`, a pinned dev dependency) fails the test instead of skipping it.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { registerHooks } from "node:module";
import test from "node:test";
import { fileURLToPath } from "node:url";

let react = null;
try {
  react = await import("react");
} catch (e) {
  if (e?.code !== "ERR_MODULE_NOT_FOUND") throw e;
}
let deps = null;
if (react) {
  const [{ transformSync }, server] = await Promise.all([import("rolldown/experimental"), import("react-dom/server")]);
  deps = { transformSync, createElement: react.createElement, render: server.renderToStaticMarkup };
}

let rows = null;
if (deps) {
  registerHooks({
    load(url, context, next) {
      if (!url.startsWith("file:") || !url.endsWith(".jsx")) return next(url, context);
      const file = fileURLToPath(url);
      const out = deps.transformSync(file, readFileSync(file, "utf8"), { jsx: { runtime: "automatic" } });
      if (out.errors?.length) throw new Error(`${file}: ${out.errors.map(String).join("; ")}`);
      return { format: "module", source: out.code, shortCircuit: true };
    },
  });
  const [{ DocRow }, { FolderRow }] = await Promise.all([import("./DocRow.jsx"), import("./FolderRow.jsx")]);
  rows = { DocRow, FolderRow };
}
const skip = deps ? false : "React not installed (npm ci in apps/launcher)";

const doc = { site: "react", version: "19", state: "ready", index: "missing", used_by: [], pages: 412, bytes: 38e6, modified_unix: 1763683200 };
const folder = { path: "D:/docs/atlas.db", exists: true, index: "stale" };
const noop = () => {};

/** The row's buttons in order, each with its name, `aria-disabled` and `disabled`. */
function buttons(html) {
  return [...html.matchAll(/<button\b([^>]*)>/g)].map(([, attrs]) => ({
    cls: /class="([^"]*)"/.exec(attrs)?.[1],
    label: /aria-label="([^"]*)"/.exec(attrs)?.[1],
    ariaDisabled: /aria-disabled="true"/.test(attrs),
    disabled: /\sdisabled=""/.test(attrs),
    describedBy: /aria-describedby="([^"]*)"/.exec(attrs)?.[1],
  }));
}

/** The text of the element a button's `aria-describedby` names. */
const reasonOf = (html, button) => new RegExp(`id="${button.describedBy}" hidden="">([^<]*)<`).exec(html)?.[1];

const docRow = (props) => deps.render(deps.createElement(rows.DocRow, { d: doc, paused: false, onRemove: noop, onBuild: noop, ...props }));
const folderRow = (props) => deps.render(deps.createElement(rows.FolderRow, { c: folder, onRemove: noop, onBuild: noop, ...props }));

test("a doc row shows its index and puts Build index directly before Trash", { skip }, () => {
  const html = docRow();
  assert.match(html, /Search index: <\/span>Missing/);
  const actions = /<span class="row-actions">([\s\S]*)<\/span><\/li>$/.exec(html)?.[1] ?? "";
  const b = buttons(actions);
  assert.deepEqual(b.map((x) => x.cls.split(" ")[0]), ["idx-btn", "trash"], "Build, then Trash, and nothing between");
  assert.equal(b[0].label, "Build search index for react 19");
  assert.equal(b[0].ariaDisabled, false);
  assert.equal(b[1].label, "Remove react 19");
  // The button's description is the reason text rendered beside it.
  assert.equal(
    reasonOf(html, b[0]),
    "No search index yet: searches use the slower full-text scan. Build it to speed them up. Click to build it now.",
  );
});

test("a doc row's Build index is off but focusable while busy, crawled or building", { skip }, () => {
  for (const [props, why] of [
    [{ busy: true }, "Being removed"],
    [{ crawling: true }, "Being crawled or indexed: build the search index when it ends"],
    [{ building: true }, "Building the search index…"],
    [{ d: { ...doc, index: "building" } }, "Building the search index…"],
    [{ d: { ...doc, index: null } }, "This corpus has no search index to build"],
  ]) {
    const html = docRow(props);
    const [build] = buttons(html);
    assert.equal(build.ariaDisabled, true, JSON.stringify(props));
    assert.equal(build.disabled, false, "stays in the tab order");
    assert.equal(reasonOf(html, build), why, JSON.stringify(props));
  }
  const building = buttons(docRow({ building: true }));
  assert.equal(building[0].label, "Building search index for react 19");
  assert.equal(building[1].disabled, true, "Trash is off while the index builds");
  assert.equal(building[1].label, "Remove react 19", "without claiming to remove");
  const elsewhere = buttons(docRow({ d: { ...doc, index: "building" } }));
  assert.equal(elsewhere[0].ariaDisabled, true, "another process builds it");
  assert.equal(elsewhere[1].disabled, true, "Trash is off while another process builds it");
  assert.equal(buttons(docRow({ busy: true }))[1].label, "Removing react 19");
});

test("a folder corpus row shows its index and puts Build index directly before Trash", { skip }, () => {
  const html = folderRow();
  assert.match(html, /Search index: <\/span>Stale/);
  const b = buttons(html);
  assert.deepEqual(b.map((x) => x.cls.split(" ")[0]), ["idx-btn", "trash"]);
  assert.equal(b[0].label, "Build search index for atlas");
  assert.equal(b[0].ariaDisabled, false);
  // No index to build (doc site, encrypted, or missing file): off.
  assert.equal(buttons(folderRow({ c: { path: "E:/old/handbook.db", exists: false } }))[0].ariaDisabled, true);
  const building = buttons(folderRow({ building: true }));
  assert.equal(building[0].ariaDisabled, true);
  assert.equal(building[1].disabled, true);
  const elsewhere = folderRow({ c: { ...folder, index: "building" } });
  assert.equal(buttons(elsewhere)[1].disabled, true, "Trash is off while another process builds it");
  assert.equal(reasonOf(elsewhere, buttons(elsewhere)[0]), "Building the search index…");
});
