import { describe, it } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { spawnSync } from "node:child_process";
import {
  lintSource,
  lintStructure,
  ratchet,
  updatedBaseline,
  loadBaseline,
  saveBaseline,
  RATCHET_RULES,
  RATCHET_HELP,
} from "./lint_launcher.mjs";

describe("lint_launcher", () => {
  it("flags empty and comment-only catch blocks", () => {
    const findings = lintSource(`
      try { work(); } catch (e) {}
      try { work(); } catch { /* silent */ }
    `);
    assert.equal(findings.length, 2);
    assert.deepEqual(findings.map((f) => f.rule), ["no-empty-catch", "no-empty-catch"]);
  });

  it("allows empty catch with explicit ignore reason", () => {
    const findings = lintSource(`
      try { work(); } catch {
        // ignore: best-effort cleanup when window is already closed
      }
    `);
    assert.equal(findings.length, 0);
  });

  it("flags debugger, var, eval, new Function, dangerouslySetInnerHTML", () => {
    const findings = lintSource(`
      debugger;
      var x = 1;
      eval("1+1");
      const f = new Function("return 1");
      const el = <div dangerouslySetInnerHTML={{ __html: s }} />;
    `);
    assert.deepEqual(
      findings.map((f) => f.rule),
      ["no-debugger", "no-var", "no-unsafe-eval", "no-unsafe-eval", "no-unsafe-eval"]
    );
  });

  it("flags loose == / != except null checks", () => {
    const findings = lintSource(`
      if (a == b) {}
      if (a != 0) {}
      if (a == null) {}
      if (null != b) {}
      if (a === b && a !== c) {}
    `);
    assert.equal(findings.length, 2);
    assert.deepEqual(findings.map((f) => f.rule), ["eqeqeq-null", "eqeqeq-null"]);
  });

  it("ignores matches inside strings, comments, template literals, and regexes", () => {
    const findings = lintSource(`
      // var x = 1; debugger; eval("x"); a == b; catch {}
      /* var y = 2; dangerouslySetInnerHTML */
      const s1 = "var a = 1; debugger; eval('x'); a == b";
      const s2 = 'catch (e) {} new Function("x")';
      const t = \`var \${ok === 1} debugger == 2\`;
      const re = /var|debugger|==/;
      const obj = { var: 1, debugger: 2 };
      obj.eval("safe method");
    `);
    assert.equal(findings.length, 0);
  });

  it("supports reasoned lint-ignore suppression on same or previous line", () => {
    const findings = lintSource(`
      // lint-ignore: eqeqeq-null — intentional coercion test
      if (a == b) {}
      var legacy = 1; // lint-ignore: no-var — legacy fixture
    `);
    assert.equal(findings.length, 0);
  });

  it("exits non-zero when CLI scans a directory with a violation", () => {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "lint-launcher-test-"));
    try {
      fs.writeFileSync(path.join(tmpDir, "bad.js"), "try { x(); } catch (e) {}\n", "utf8");
      const res = spawnSync(process.execPath, ["scripts/lint_launcher.mjs", tmpDir], {
        encoding: "utf8",
      });
      assert.equal(res.status, 1);
      assert.match(res.stderr, /\[no-empty-catch\]/);
    } finally {
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  });
});

const SRC = "apps/launcher/src";
const rulesOf = (findings) => findings.map((f) => `${f.rule}:${f.file.split("/").pop()}:${f.line}`);

describe("lint_launcher ratcheted rules (#327)", () => {
  it("flags module mocking in tests and allows plain fakes", () => {
    const bad = lintStructure([
      {
        path: `${SRC}/a.test.jsx`,
        source: 'vi.mock("./data.js", () => ({}));\nvi.doMock("x");\njest.mock("y");\nmock.module("z");\n',
      },
    ]);
    assert.deepEqual(rulesOf(bad), [
      "no-module-mock:a.test.jsx:1",
      "no-module-mock:a.test.jsx:2",
      "no-module-mock:a.test.jsx:3",
      "no-module-mock:a.test.jsx:4",
    ]);
    const good = lintStructure([
      {
        path: `${SRC}/a.test.jsx`,
        source: 'const fake = vi.fn();\nrender(<A load={fake} />);\nconst s = "vi.mock(x)"; // vi.mock(y)\n',
      },
    ]);
    assert.deepEqual(good, []);
  });

  it("requires a colocated test for every logic module", () => {
    const files = [
      { path: `${SRC}/format.js`, source: "export const f = 1;\n" },
      { path: `${SRC}/format.test.js`, source: "" },
      { path: `${SRC}/lonely.js`, source: "export const g = 2;\n" },
      { path: `${SRC}/fixtures.js`, source: "export const data = [];\n" },
      { path: `${SRC}/Widget.jsx`, source: "export default function Widget() {}\n" },
    ];
    assert.deepEqual(rulesOf(lintStructure(files)), ["colocated-test:lonely.js:1"]);
  });

  it("requires a component file to export the component it is named after", () => {
    const ok = [
      "export default function Library() {}\n",
      "export function Library() {}\n",
      "export const Library = () => null;\n",
      "function Library() {}\nexport { Library };\n",
      "function Inner() {}\nexport { Inner as Library };\n",
      "function Library() {}\nexport default Library;\n",
      "export const helper = 1;\nexport function Library() {}\n",
    ];
    for (const source of ok) {
      assert.deepEqual(lintStructure([{ path: `${SRC}/Library.jsx`, source }]), [], source);
    }
    const bad = lintStructure([
      { path: `${SRC}/Library.jsx`, source: "export default function Libary() {}\nexport const Row = 1;\n" },
      { path: `${SRC}/Other.jsx`, source: "export default () => null;\n" },
      { path: `${SRC}/ui.jsx`, source: "export function Tip() {}\n" },
      { path: `${SRC}/main.jsx`, source: "render();\n" },
    ]);
    assert.deepEqual(rulesOf(bad), ["component-filename:Library.jsx:1", "component-filename:Other.jsx:1"]);
    assert.match(bad[0].message, /does not export `Library`.*Libary, Row/);
  });

  it("flags raw colors and sizes in strings and CSS but not tokens", () => {
    const bad = lintStructure([
      {
        path: `${SRC}/Card.jsx`,
        source:
          'export function Card() {\n  return <div style={{ color: "#ff0000", margin: "12px", background: `rgb(0 0 0 / .5)` }} />;\n}\n',
      },
      { path: `${SRC}/a.css`, source: ".a { color: #abc; font-size: 13px; border-radius: 4px; padding: 9px; }\n" },
    ]);
    assert.deepEqual(rulesOf(bad), [
      "raw-color:Card.jsx:2",
      "raw-size:Card.jsx:2",
      "raw-color:Card.jsx:2",
      "raw-color:a.css:1",
      "raw-size:a.css:1",
      "raw-size:a.css:1",
    ]);
    const good = lintStructure([
      {
        path: `${SRC}/Card.jsx`,
        source:
          'export function Card() {\n  // #ff0000 12px\n  return <a href="#top" style={{ color: "var(--acc)", margin: "var(--sp)" }}>#123 of 12 items</a>;\n}\n',
      },
      {
        path: `${SRC}/a.css`,
        source:
          ":root { --acc: #5fd3c3; --shade: rgb(0 0 0 / .4);\n  --r-ctl: 9px; }\n/* #fff 12px */\n.a { color: var(--acc); font-size: var(--t-m); border-radius: var(--r-ctl); padding: 9px; }\n",
      },
      { path: `${SRC}/fixtures.js`, source: 'export const sample = "#ff0000";\n' },
      { path: `${SRC}/fixtures.test.js`, source: 'const c = "#ff0000";\n' },
    ]);
    assert.deepEqual(good, []);
  });

  it("flags a rule that follows a token declaration with no trailing semicolon", () => {
    const found = lintStructure([{ path: `${SRC}/a.css`, source: `:root { --x: 1 }
.a { color: #abc; }
` }]);
    assert.deepEqual(rulesOf(found), ["raw-color:a.css:2"]);
  });

  it("flags raw sizes in font shorthands", () => {
    const found = lintStructure([
      { path: `${SRC}/a.css`, source: `.a { font: 600 13px/1.4 var(--sans); }
.b { font: var(--t-m) var(--sans); }
` },
    ]);
    assert.deepEqual(rulesOf(found), ["raw-size:a.css:1"]);
  });

  it("flags named colors in CSS values only", () => {
    const bad = lintStructure([
      { path: `${SRC}/a.css`, source: `.a { color: white }
.b { border: 1px solid Black; }
` },
    ]);
    assert.deepEqual(rulesOf(bad), ["raw-color:a.css:1", "raw-color:a.css:2"]);
    const good = lintStructure([
      {
        path: `${SRC}/a.css`,
        source:
          `.red:hover { white-space: nowrap; color: var(--white); background: transparent; }
.a::after { content: "white"; font-family: Arial Black; }
`,
      },
    ]);
    assert.deepEqual(good, []);
  });

  it("points color and size help at tokens.css", () => {
    for (const rule of ["raw-color", "raw-size"]) {
      assert.match(RATCHET_HELP[rule], /apps\/launcher\/src\/tokens\.css/);
      assert.doesNotMatch(RATCHET_HELP[rule], /styles\.css/);
    }
  });

  it("ratchet: growth and new files fail with every site, equal passes, lower is stale", () => {
    const f = (file, line) => ({ file, line, col: 1, rule: "raw-color", message: "raw color" });
    const findings = [f("a.css", 1), f("a.css", 5), f("b.css", 2)];
    const { errors, stale } = ratchet(findings, { "raw-color": { "a.css": 1 } }, ["raw-color"]);
    assert.deepEqual(errors.map((e) => `${e.file}:${e.line}${e.note}`), [
      "a.css:1 (baseline 1, now 2)",
      "a.css:5 (baseline 1, now 2)",
      "b.css:2",
    ]);
    assert.deepEqual(stale, []);
    assert.deepEqual(ratchet([f("a.css", 1)], { "raw-color": { "a.css": 1 } }, ["raw-color"]), { errors: [], stale: [] });
    const lower = ratchet([f("a.css", 1)], { "raw-color": { "a.css": 3 } }, ["raw-color"]);
    assert.equal(lower.errors.length, 0);
    assert.match(lower.stale[0], /baseline 3, now 1; lower it with --update-baseline/);
    assert.equal(ratchet([f("a.css", 1)], {}, ["raw-color"]).errors.length, 1);
  });

  it("update lowers counts and never raises one; baseline file round-trips sorted", () => {
    const f = (file) => ({ file, line: 1, col: 1, rule: "raw-size", message: "m" });
    const next = updatedBaseline([f("a"), f("a"), f("c")], { "raw-size": { a: 5, b: 2 }, other: { x: 1 } }, ["raw-size"]);
    assert.deepEqual(next["raw-size"], { a: 2, c: 1 });
    assert.deepEqual(next.other, { x: 1 });
    assert.deepEqual(updatedBaseline([f("a"), f("a")], { "raw-size": { a: 1 } }, ["raw-size"])["raw-size"], { a: 1 });
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "lint-baseline-test-"));
    try {
      const file = path.join(dir, "b.json");
      saveBaseline({ z: { b: 1, a: 2 }, a: {} }, file);
      assert.deepEqual(Object.keys(JSON.parse(fs.readFileSync(file, "utf8"))), ["_doc", "a", "z"]);
      assert.deepEqual(loadBaseline(file), { a: {}, z: { a: 2, b: 1 } });
      assert.deepEqual(loadBaseline(path.join(dir, "missing.json")), {});
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });

  it("every ratcheted rule tells the agent what to write and where the doc is", () => {
    for (const rule of RATCHET_RULES) assert.match(RATCHET_HELP[rule], /docs\/RUST-RULES\.md#launcher-javascript/);
  });

  it("CLI fails a new colocation gap with the instruction line, and passes the real launcher in one line", () => {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "lint-launcher-ratchet-"));
    try {
      fs.writeFileSync(path.join(tmpDir, "lonely.js"), "export const x = 1;\n", "utf8");
      const bad = spawnSync(process.execPath, ["scripts/lint_launcher.mjs", tmpDir], { encoding: "utf8" });
      assert.equal(bad.status, 1);
      assert.match(bad.stderr, /lonely\.js:1:1 \[colocated-test\]/);
      assert.match(bad.stderr, /launcher-lint: \[colocated-test\] Add <module>\.test\.js/);
      const good = spawnSync(process.execPath, ["scripts/lint_launcher.mjs"], { encoding: "utf8" });
      assert.equal(good.status, 0, good.stderr);
      assert.equal(good.stdout.trim().split("\n").length, 1);
      assert.match(good.stdout, /^Launcher lint clean: 0 findings across \d+ files/);
    } finally {
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  });
});
