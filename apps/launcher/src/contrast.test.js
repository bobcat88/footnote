import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

const tokensCss = readFileSync(new URL("./tokens.css", import.meta.url), "utf8");

function parseBlock(selector) {
  const escaped = selector.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  const match = tokensCss.match(new RegExp(`${escaped}\\s*\\{([\\s\\S]*?)\\}`));
  assert.ok(match, `Missing CSS block for ${selector}`);
  const vars = {};
  for (const [, name, value] of match[1].matchAll(/(--[\w-]+)\s*:\s*([^;]+);/g)) {
    vars[name] = value.trim();
  }
  return vars;
}

function relativeLuminance(hex) {
  const raw = hex.replace("#", "");
  const full = raw.length === 3 ? raw.split("").map((c) => c + c).join("") : raw;
  assert.match(full, /^[0-9a-f]{6}$/i, `Expected hex color, got ${hex}`);
  const channels = [0, 2, 4].map((i) => {
    const c = parseInt(full.slice(i, i + 2), 16) / 255;
    return c <= 0.03928 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4;
  });
  return 0.2126 * channels[0] + 0.7152 * channels[1] + 0.0722 * channels[2];
}

function contrastRatio(a, b) {
  const [hi, lo] = [relativeLuminance(a), relativeLuminance(b)].sort((x, y) => y - x);
  return (hi + 0.05) / (lo + 0.05);
}

test("all 5 palettes have >= 4.5:1 WCAG AA contrast for --acc-ink on --ok and --bad", () => {
  const root = parseBlock(":root");
  const palettes = [
    ["afterglow", root],
    ["graphite", { ...root, ...parseBlock(':root[data-palette="graphite"]') }],
    ["midnight", { ...root, ...parseBlock(':root[data-palette="midnight"]') }],
    ["ember", { ...root, ...parseBlock(':root[data-palette="ember"]') }],
    ["daylight", { ...root, ...parseBlock(':root[data-palette="daylight"]') }],
  ];

  for (const [name, vars] of palettes) {
    const ink = vars["--acc-ink"];
    const ok = vars["--ok"];
    const bad = vars["--bad"];
    assert.ok(ink && ok && bad, `${name} missing --acc-ink/--ok/--bad`);
    const okRatio = contrastRatio(ink, ok);
    const badRatio = contrastRatio(ink, bad);
    assert.ok(okRatio >= 4.5, `${name}: --acc-ink (${ink}) on --ok (${ok}) contrast ${okRatio.toFixed(2)}:1 < 4.5:1`);
    assert.ok(badRatio >= 4.5, `${name}: --acc-ink (${ink}) on --bad (${bad}) contrast ${badRatio.toFixed(2)}:1 < 4.5:1`);
  }
});
