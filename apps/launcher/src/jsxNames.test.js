// Every component a launcher file renders is imported or defined in it: a missing import (the Review Inbox's `<Tip>`
// before #298) throws only when that element renders, which no other test reaches. A static read of the sources, since
// the JSX cannot be imported here without the launcher's dependencies.
import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import test from "node:test";

const dir = new URL("./", import.meta.url);

/** The capitalised names a source binds: imports, declarations, destructured parameters (`icon: Icon`, `[Icon, …]`). */
function bound(src) {
  const names = new Set();
  for (const [, clause] of src.matchAll(/import\s+([^;]*?)\s+from\s+["'][^"']+["']/g)) {
    const def = /^([A-Za-z_$][\w$]*)/.exec(clause);
    if (def) names.add(def[1]);
    for (const part of /\{([^}]*)\}/.exec(clause)?.[1].split(",") ?? []) {
      const name = part.trim().split(/\s+as\s+/).pop();
      if (name) names.add(name);
    }
  }
  for (const [, name] of src.matchAll(/\b(?:function|class|const|let|var)\s+([A-Z][\w$]*)/g)) names.add(name);
  for (const [, name] of src.matchAll(/\w\s*:\s*([A-Z][\w$]*)\s*(?=[,}=])/g)) names.add(name);
  for (const [, name] of src.matchAll(/[[,]\s*([A-Z][\w$]*)\s*(?=[,\]])/g)) names.add(name);
  return names;
}

test("every component a launcher .jsx file renders is imported or defined there", () => {
  const files = readdirSync(dir).filter((f) => f.endsWith(".jsx"));
  assert.ok(files.includes("ReviewInbox.jsx"));
  for (const file of files) {
    const src = readFileSync(new URL(file, dir), "utf8");
    const names = bound(src);
    const used = new Set([...src.matchAll(/<([A-Z][\w$]*)(?=[\s/>])/g)].map(([, name]) => name));
    assert.deepEqual([...used].filter((name) => !names.has(name)), [], `${file} renders a component it never imports`);
  }
});
