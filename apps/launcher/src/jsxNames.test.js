// Scope-aware `no-undef` check across all src/**/*.{js,jsx} (#380, #858):
// a missing import only fails when that branch executes or renders, as a ReferenceError in the window.
import { test } from "node:test";
import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import { dirname, join, relative } from "node:path";
import { fileURLToPath } from "node:url";
import { hasNoUndefParser, lintNoUndef } from "../../../scripts/lint_launcher.mjs";

const dir = dirname(fileURLToPath(import.meta.url));

function collectJsFiles(root, out = []) {
  for (const entry of readdirSync(root, { withFileTypes: true })) {
    const full = join(root, entry.name);
    if (entry.isDirectory()) collectJsFiles(full, out);
    else if (entry.isFile() && /\.(?:js|jsx)$/.test(entry.name)) out.push(full);
  }
  return out;
}

test("scope-aware no-undef catches undefined calls, constants, and JSX tags", () => {
  assert.equal(hasNoUndefParser(), true, "rolldown/parseAst must be available after npm ci");
  const bad = lintNoUndef(
    `import { Used } from "./x.js";
export function Demo({ a = missingDefault }) {
  const obj = { ok: 1, [computedMiss]: 2 };
  const fn = () => hoistedLater();
  function hoistedLater() { return missingCall(a, obj.ok, missingConst); }
  return <><Used /><MissingTag>{<ns.Sub />}</MissingTag></>;
}
`,
    "Demo.jsx",
  );
  assert.deepEqual(
    bad.map((f) => f.message),
    [
      "'missingDefault' is not defined",
      "'computedMiss' is not defined",
      "'missingCall' is not defined",
      "'missingConst' is not defined",
      "'MissingTag' is not defined",
      "'ns' is not defined",
    ],
  );
});

test("scope-aware no-undef allows shadowed locals, hoisted decls, catch params, and globals", () => {
  const good = lintNoUndef(
    `import React, { useState as st } from "react";
export function Demo({ icon: Icon, label = "ok" }) {
  const [n, setN] = st(0);
  const later = () => helper(n);
  function helper(x) {
    try {
      return localStorage.getItem(String(x)) ?? Math.max(x, 1);
    } catch (err) {
      console.warn(err);
      return null;
    }
  }
  const f = function selfRef(k) { return k > 0 ? selfRef(k - 1) : arguments.length; };
  for (let i = 0; i < 1; i++) { f(i); }
  return <div className="a" onClick={() => setN(later() ?? 0)}><Icon />{label}</div>;
}
`,
    "Demo.jsx",
  );
  assert.deepEqual(good, []);
});

test("every identifier and JSX component in src/**/*.{js,jsx} is defined or imported", () => {
  assert.equal(hasNoUndefParser(), true, "rolldown/parseAst must be available after npm ci");
  const missing = [];
  for (const file of collectJsFiles(dir).sort()) {
    const src = readFileSync(file, "utf8");
    const rel = relative(dir, file).replaceAll("\\", "/");
    for (const f of lintNoUndef(src, file)) {
      missing.push(`${rel}:${f.line}:${f.col} ${f.message}`);
    }
  }
  assert.deepEqual(missing, []);
});
