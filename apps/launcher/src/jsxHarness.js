// Launcher components under `node --test` (#425): `.jsx` modules compile on import and render to markup.
// Needs the launcher's dependencies (`npm ci` in apps/launcher): tests skip only when React is not installed. With React
// there, a missing or broken JSX transform (`rolldown`, a pinned dev dependency) fails the test instead of skipping it.
import { readFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { fileURLToPath } from "node:url";

let react = null;
try {
  react = await import("react");
} catch (e) {
  if (e?.code !== "ERR_MODULE_NOT_FOUND") throw e;
}

/** Compiles every later `.jsx` import with rolldown's transform; returns what a test renders with. */
async function withJsx() {
  const [{ transformSync }, server] = await Promise.all([import("rolldown/experimental"), import("react-dom/server")]);
  registerHooks({
    load(url, context, next) {
      if (!url.startsWith("file:") || !url.endsWith(".jsx")) return next(url, context);
      const file = fileURLToPath(url);
      const out = transformSync(file, readFileSync(file, "utf8"), { jsx: { runtime: "automatic" } });
      if (out.errors?.length) throw new Error(`${file}: ${out.errors.map(String).join("; ")}`);
      return { format: "module", source: out.code, shortCircuit: true };
    },
  });
  return { createElement: react.createElement, render: server.renderToStaticMarkup };
}

/** React's `createElement` and `renderToStaticMarkup` (as `render`), or null without React. */
export const deps = react ? await withJsx() : null;

/** The `skip` option of a test that renders a component. */
export const skip = deps ? false : "React not installed (npm ci in apps/launcher)";
