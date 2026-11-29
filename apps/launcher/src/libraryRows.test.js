// Library rows rendered to markup (#425): Build index sits just before Trash, names its corpus, and stays focusable when off.
// Needs the launcher's dependencies (`npm ci` in apps/launcher) for React and the JSX transform; skipped without them.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { registerHooks } from "node:module";
import test from "node:test";
import { fileURLToPath } from "node:url";

let deps = null;
try {
  const [{ transformSync }, react, server] = await Promise.all([
    import("rolldown/experimental"),
    import("react"),
    import("react-dom/server"),
  ]);
  deps = { transformSync, createElement: react.createElement, render: server.renderToStaticMarkup };
} catch {
  // Launcher dependencies not installed.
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
  rows = await import("./LibraryRows.jsx");
}
const skip = deps ? false : "launcher dependencies not installed (npm ci in apps/launcher)";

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
  const reason = new RegExp(`id="${b[0].describedBy}" hidden="">([^<]*)<`).exec(html)?.[1];
  assert.match(reason, /No search index yet/);
});

test("a doc row's Build index is off but focusable while busy, crawled or building", { skip }, () => {
  for (const [props, why] of [[{ busy: true }, /./], [{ crawling: true }, /crawled or indexed/], [{ building: true }, /Building/]]) {
    const html = docRow(props);
    const [build] = buttons(html);
    assert.equal(build.ariaDisabled, true, JSON.stringify(props));
    assert.equal(build.disabled, false, "stays in the tab order");
    const reason = new RegExp(`id="${build.describedBy}" hidden="">([^<]*)<`).exec(html)?.[1];
    assert.match(reason, why);
  }
  const building = buttons(docRow({ building: true }));
  assert.equal(building[0].label, "Building search index for react 19");
  assert.equal(building[1].disabled, true, "Trash is off while the index builds");
  assert.equal(building[1].label, "Remove react 19", "without claiming to remove");
  assert.equal(buttons(docRow({ d: { ...doc, index: "building" } }))[0].ariaDisabled, true, "another process builds it");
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
});
