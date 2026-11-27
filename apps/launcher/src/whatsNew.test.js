// npm test
import { test } from "node:test";
import assert from "node:assert/strict";
import { clip, whatsNew } from "./whatsNew.js";

test("whatsNew keeps top Main changes bullets and skips collapsible <details> full changelog", () => {
  const md = [
    "## Windows: download the installer",
    "",
    "**[Footnote-Setup-0.13.0-x64.exe](https://example.com)** (18 MB): installer.",
    "",
    "<!-- windows-installer -->",
    "",
    "## Main changes",
    "",
    "- **Fast startup** (#190): opens the tray launcher right away.",
    "- **Vulkan GPU add-on** (PR #192): optional `ggml-vulkan.dll` download with",
    "  hash verification.",
    "",
    "<details>",
    "<summary>Full changelog</summary>",
    "",
    "### New",
    "- **Detailed item A** (#193): should stay out of hover card.",
    "- **Detailed item B** (#194): should stay out of hover card.",
    "",
    "### Fixed",
    "- **Small fix** (#195): should stay out of hover card.",
    "",
    "</details>",
  ].join("\n");

  assert.deepEqual(whatsNew(md), {
    shown: [
      "**Fast startup**: opens the tray launcher right away.",
      "**Vulkan GPU add-on**: optional ggml-vulkan.dll download with hash verification.",
    ],
    more: 0,
  });
});

test("whatsNew skips single-line and multi-line HTML comments without hiding later bullets", () => {
  const md = [
    "<!-- - **Commented single line**: must not show -->",
    "<!--",
    "- **Commented multi-line**: must not show",
    "<details>",
    "-->",
    "- **Real bullet after comment**: must show even though comment held `<details>`.",
    "<!-- trailing comment",
    "- **Also hidden** -->",
    "- **Second real bullet**: skips `<!-- inline -->` literal in backticks too.",
  ].join("\n");

  assert.deepEqual(whatsNew(md), {
    shown: [
      "**Real bullet after comment**: must show even though comment held <details>.",
      "**Second real bullet**: skips <!-- inline --> literal in backticks too.",
    ],
    more: 0,
  });
});

test("whatsNew skips nested, attributed, uppercase, and single-line <details> blocks", () => {
  const md = [
    "- **Before details**: visible first bullet",
    "<DETAILS open>",
    "<summary>Outer</summary>",
    "<details><summary>Inner</summary>",
    "- **Inner hidden**: skip",
    "</details>",
    "- **Outer hidden**: still inside outer details, must skip",
    "</DETAILS>",
    "  indented text after details must not append to first bullet",
    "<details><summary>Inline</summary> - **Inline hidden**: skip </details>",
    "- **After details**: visible second bullet",
  ].join("\n");

  assert.deepEqual(whatsNew(md), {
    shown: [
      "**Before details**: visible first bullet",
      "**After details**: visible second bullet",
    ],
    more: 0,
  });
});

test("whatsNew ignores fenced code blocks and counts only visible bullets for shown and more", () => {
  const longDesc = "word ".repeat(40).trim();
  const md = [
    "```markdown",
    "- **Code sample bullet**: must not appear",
    "<details>",
    "```",
    ...Array.from({ length: 8 }, (_, i) => `- **Change ${i + 1}** (#${10 + i}): ${i === 0 ? longDesc : "short note"}:`),
    "<details>",
    "<summary>Full changelog</summary>",
    ...Array.from({ length: 10 }, (_, i) => `- **Hidden ${i + 1}**: not counted in more`),
    "</details>",
  ].join("\n");

  const res = whatsNew(md);
  assert.equal(res.shown.length, 6);
  assert.equal(res.more, 2);
  assert.ok(res.shown[0].endsWith("…"));
  assert.equal((res.shown[0].match(/\*\*/g) ?? []).length % 2, 0);
  assert.equal(res.shown[1], "**Change 2**: short note");
});

test("whatsNew ignores nested sub-bullets and handles empty or nullish inputs", () => {
  const md = [
    "- **Parent change**: summary",
    "  - nested detail line",
    "  * another nested line",
    "* **Star bullet**: supported at top level",
  ].join("\n");

  assert.deepEqual(whatsNew(md), {
    shown: ["**Parent change**: summary", "**Star bullet**: supported at top level"],
    more: 0,
  });
  assert.deepEqual(whatsNew(null), { shown: [], more: 0 });
  assert.deepEqual(whatsNew(""), { shown: [], more: 0 });
  assert.equal(clip("hello world", 20), "hello world");
});
