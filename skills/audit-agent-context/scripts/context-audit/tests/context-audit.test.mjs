import { test } from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { auditContext } from '../context-audit.mjs';

const SCRIPT = resolve(dirname(fileURLToPath(import.meta.url)), '..', 'context-audit.mjs');

function withTempDir(fn) {
  const dir = mkdtempSync(join(tmpdir(), 'context-audit-'));
  try {
    return fn(dir);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

function writeRel(root, relPath, content) {
  const full = join(root, relPath);
  mkdirSync(dirname(full), { recursive: true });
  writeFileSync(full, content, 'utf8');
}

function runCli(args) {
  return spawnSync(process.execPath, [SCRIPT, ...args], { encoding: 'utf8' });
}

test('classifies always-injected vs on-demand files and skips fixture/ignored dirs', () => {
  withTempDir((dir) => {
    writeRel(dir, 'AGENTS.md', '# Agents\nKeep builds green across every target.\n');
    writeRel(dir, 'CLAUDE.md', '# Claude\nSee AGENTS.md.\n');
    writeRel(dir, 'GEMINI.md', '# Gemini\n');
    writeRel(dir, '.cursorrules', 'Use strict typing.\n');
    writeRel(dir, '.cursor/rules/style.mdc', 'Prefer concise diffs.\n');
    writeRel(dir, '.github/copilot-instructions.md', 'Follow repo conventions.\n');
    writeRel(dir, '.windsurfrules', 'Check tests first.\n');
    writeRel(dir, '.clinerules', 'Keep functions small.\n');
    writeRel(dir, 'rules/lean/LEAN-B.md', '# Lean B\n');
    writeRel(dir, 'skills/demo/SKILL.md', '# Demo skill\n');
    writeRel(dir, 'skills/demo/references/check.md', '# Checklist\n');
    writeRel(dir, 'docs/agents/guide.md', '# Agent guide\n');
    writeRel(dir, '.agents/notes.md', '# Notes\n');
    // Should be ignored:
    writeRel(dir, 'tests/AGENTS.md', 'fixture');
    writeRel(dir, 'fixtures/CLAUDE.md', 'fixture');
    writeRel(dir, 'node_modules/pkg/AGENTS.md', 'dependency');
    writeRel(dir, 'docs/README.md', 'regular doc');
    writeRel(dir, 'skills/demo/_sources.md', 'maintainer only');

    const report = auditContext(dir);
    const injected = report.files.filter((f) => f.scope === 'injected').map((f) => f.path);
    const onDemand = report.files.filter((f) => f.scope === 'on-demand').map((f) => f.path);

    assert.deepEqual(injected, [
      '.clinerules',
      '.cursor/rules/style.mdc',
      '.cursorrules',
      '.github/copilot-instructions.md',
      '.windsurfrules',
      'AGENTS.md',
      'CLAUDE.md',
      'GEMINI.md',
    ]);
    assert.deepEqual(onDemand, [
      '.agents/notes.md',
      'docs/agents/guide.md',
      'rules/lean/LEAN-B.md',
      'skills/demo/references/check.md',
      'skills/demo/SKILL.md',
    ]);
    assert.equal(report.totals.injected.files, injected.length);
    assert.equal(report.totals.on_demand.files, onDemand.length);
  });
});

test('detects cross-file and same-file duplicate non-trivial lines only', () => {
  withTempDir((dir) => {
    const shared = 'Run the repository check script before opening any merge request.';
    const repeated = 'Document every public environment variable inside the setup guide.';
    writeRel(
      dir,
      'AGENTS.md',
      `# Shared Heading Here\n---\n\`\`\`\nshort line\n- ${shared}\n${repeated}\n${repeated}\n`,
    );
    writeRel(
      dir,
      'CLAUDE.md',
      `# Shared Heading Here\n---\n\`\`\`\nshort line\n  ${shared}  \n`,
    );

    const report = auditContext(dir);
    assert.equal(report.cross_file_duplicates.length, 1);
    assert.deepEqual(report.cross_file_duplicates[0].files, ['AGENTS.md', 'CLAUDE.md']);
    assert.equal(report.same_file_duplicates.length, 1);
    assert.deepEqual(report.same_file_duplicates[0].files, ['AGENTS.md']);
  });
});

test('flags mechanical rule candidates with rule id, line number, and snippet', () => {
  withTempDir((dir) => {
    writeRel(
      dir,
      'AGENTS.md',
      [
        '# Rules',
        'Never commit generated binaries directly to main.',
        'Always run the linter before pushing code.',
        'Keep helper functions <= 40 lines when possible.',
        'Do not edit production configs without explicit approval.',
        '```',
        'Short note inside fence.',
      ].join('\n'),
    );

    const report = auditContext(dir);
    const byId = new Set(report.mechanical_candidates.map((c) => `${c.id}@${c.line}`));
    assert.ok(byId.has('M1-prohibition@2'));
    assert.ok(byId.has('M2-mandatory-command@3'));
    assert.ok(byId.has('M3-numeric-limit@4'));
    assert.ok(byId.has('M1-prohibition@5'));
    assert.ok(byId.has('M4-conditional-guard@5'));
    assert.ok(report.mechanical_candidates.every((c) => c.path === 'AGENTS.md' && c.snippet.length > 0));
  });
});

test('--strict passes when clean and fails on byte limit or cross-file duplicate', () => {
  withTempDir((dir) => {
    writeRel(dir, 'AGENTS.md', 'Unique concise instruction line.\n');
    const passRes = runCli([dir, '--strict', '--max-injected-bytes', '200']);
    assert.equal(passRes.status, 0, passRes.stderr);

    const sizeFail = runCli([dir, '--strict', '--max-injected-bytes', '10']);
    assert.equal(sizeFail.status, 1);
    assert.match(sizeFail.stdout, /exceed --max-injected-bytes/);

    writeRel(dir, 'CLAUDE.md', 'Unique concise instruction line.\n');
    const dupFail = runCli([dir, '--strict', '--max-injected-bytes', '1000']);
    assert.equal(dupFail.status, 1);
    assert.match(dupFail.stdout, /cross-file duplicate/);
  });
});

test('clean empty repo exits 0 and emits valid --json schema', () => {
  withTempDir((dir) => {
    const res = runCli([dir, '--json']);
    assert.equal(res.status, 0, res.stderr);
    const data = JSON.parse(res.stdout);
    assert.deepEqual(data.files, []);
    assert.deepEqual(data.totals, {
      injected: { files: 0, bytes: 0, est_tokens: 0 },
      on_demand: { files: 0, bytes: 0, est_tokens: 0 },
    });
    assert.deepEqual(data.cross_file_duplicates, []);
    assert.deepEqual(data.same_file_duplicates, []);
    assert.deepEqual(data.mechanical_candidates, []);
    assert.deepEqual(data.violations, []);
    assert.match(data.note, /bytes\/4/);

    writeRel(dir, 'AGENTS.md', '12345');
    const res2 = runCli([dir, '--json']);
    assert.equal(res2.status, 0);
    const data2 = JSON.parse(res2.stdout);
    assert.equal(data2.files[0].bytes, 5);
    assert.equal(data2.files[0].est_tokens, 2);
  });
});

test('skips symlinked files and directories safely', (t) => {
  withTempDir((dir) => {
    writeRel(dir, 'AGENTS.md', 'Real file.\n');
    const outside = mkdtempSync(join(tmpdir(), 'context-audit-ext-'));
    try {
      writeRel(outside, 'GEMINI.md', 'Should not be followed.\n');
      try {
        symlinkSync(join(outside, 'GEMINI.md'), join(dir, 'GEMINI.md'));
        symlinkSync(outside, join(dir, 'linked-dir'));
      } catch (err) {
        if (err && (err.code === 'EPERM' || err.code === 'EACCES')) {
          t.skip(`symlink creation not permitted on this OS: ${err.code}`);
          return;
        }
        throw err;
      }
      const report = auditContext(dir);
      assert.deepEqual(report.files.map((f) => f.path), ['AGENTS.md']);
    } finally {
      rmSync(outside, { recursive: true, force: true });
    }
  });
});

test('invalid CLI arguments exit with code 2', () => {
  assert.equal(runCli(['--unknown-flag']).status, 2);
  assert.equal(runCli(['--max-injected-bytes']).status, 2);
  assert.equal(runCli(['--max-injected-bytes', '-5']).status, 2);
  assert.equal(runCli(['--max-injected-bytes', 'abc']).status, 2);
  assert.equal(runCli(['.', 'extra-arg']).status, 2);
  assert.equal(runCli([join(tmpdir(), 'definitely-missing-dir-1163')]).status, 2);
});
