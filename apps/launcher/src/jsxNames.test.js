// Every capitalized JSX tag in src/*.jsx must be imported or defined in its own file (#380):
// a missing import only fails when that branch renders, as a ReferenceError in the window.
import { test } from "node:test";
import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const dir = dirname(fileURLToPath(import.meta.url));

function declared(src) {
  const names = new Set();
  for (const m of src.matchAll(/import\s+([^;]*?)\s+from\s/g)) {
    const spec = m[1];
    const braces = spec.match(/\{([^}]*)\}/);
    if (braces) {
      for (const part of braces[1].split(",")) {
        const name = part.trim().split(/\s+as\s+/).pop();
        if (name) names.add(name);
      }
    }
    const head = spec.replace(/\{[^}]*\}/, "").replace(/\*\s+as\s+/, "");
    for (const part of head.split(",")) {
      if (part.trim()) names.add(part.trim());
    }
  }
  for (const m of src.matchAll(/\b(?:function\*?|class|const|let|var)\s+([A-Z][A-Za-z0-9_]*)/g)) names.add(m[1]);
  // Destructured locals and parameters: `const { Icon } = x`, `({ icon: Icon })`, `([Icon, label])`.
  for (const m of src.matchAll(/[{[(,]\s*(?:[a-zA-Z_][A-Za-z0-9_]*\s*:\s*)?([A-Z][A-Za-z0-9_]*)\s*(?=[,}\]=)])/g)) names.add(m[1]);
  return names;
}

test("every JSX component a file renders is imported or defined there", () => {
  const missing = [];
  for (const file of readdirSync(dir).filter((f) => f.endsWith(".jsx"))) {
    const src = readFileSync(join(dir, file), "utf8");
    const have = declared(src);
    const used = new Set([...src.matchAll(/<([A-Z][A-Za-z0-9_]*)[\s/>]/g)].map((m) => m[1]));
    for (const name of used) if (!have.has(name)) missing.push(`${file}: <${name}>`);
  }
  assert.deepEqual(missing, []);
});
