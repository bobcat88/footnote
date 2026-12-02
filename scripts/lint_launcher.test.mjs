import { describe, it } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { spawnSync } from "node:child_process";
import { lintSource } from "./lint_launcher.mjs";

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
