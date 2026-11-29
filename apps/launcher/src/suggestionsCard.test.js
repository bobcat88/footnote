// Skills' prompt-suggestions switch (#299): it shows `memory.skills`, and a click sets the other value (off too).
import assert from "node:assert/strict";
import test from "node:test";
import { footnote } from "./data.js";
import { deps, skip } from "./jsxHarness.js";
import { skillsPrereqState } from "./skills.js";

const { SuggestionsCard } = deps ? await import("./Skills.jsx") : {};
const { Switch } = deps ? await import("./ui.jsx") : {};

// The engine's sample answers (`?mock=1`), where `config set memory.skills` changes what `options` reads back.
globalThis.location = new URL("http://localhost/?mock=1&state=ok");
const readOption = async () => (await footnote("options")).options.find((o) => o.key === "memory.skills");

/** The first element of `type` in a rendered tree. */
function find(node, type) {
  if (Array.isArray(node)) {
    for (const child of node) {
      const hit = find(child, type);
      if (hit) return hit;
    }
    return null;
  }
  if (!node || typeof node !== "object") return null;
  return node.type === type ? node : find(node.props.children, type);
}

/** The card's markup, and the props it gives its `Switch`. */
function render(skillsOpt, done) {
  let props = null;
  // No DOM to click in: the card runs inside this wrapper's render (its hooks are the wrapper's), so the switch element
  // can be taken from its tree.
  const Probe = () => {
    const tree = SuggestionsCard({ skillsOpt, prereq: skillsPrereqState({ skillsOpt }), done });
    props = find(tree, Switch).props;
    return tree;
  };
  return { html: deps.render(deps.createElement(Probe)), props };
}

for (const [from, to] of [[true, false], [false, true]]) {
  test(`the switch shows memory.skills ${from}, and a click sets it to ${to}`, { skip, timeout: 5_000 }, async () => {
    await footnote("config", "set", "memory.skills", String(from));
    let done;
    const saved = new Promise((resolve) => (done = resolve));
    const { html, props } = render(await readOption(), done);

    const attrs = /<button\b([^>]*role="switch"[^>]*)>/.exec(html)?.[1] ?? "";
    assert.match(attrs, new RegExp(`aria-checked="${from}"`));
    assert.equal(props.disabled, false, "enabled while no request runs");

    // The switch's own click handler, so the value sent is its `!checked`.
    Switch(props).props.onClick();
    await saved;
    assert.equal((await readOption()).value, to);
  });
}
