import { test } from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { lint } from '../prose-lint.mjs';

const LINT_PATH = join(dirname(fileURLToPath(import.meta.url)), '..', 'prose-lint.mjs');

const ids = (t) => lint(t).map((f) => `${f.id}@${f.line}`);

test('plain text is clean', () => {
  assert.deepEqual(ids('The loader parses the file.\nA column rename fails the build.\n'), []);
});

test('tells are caught with their line numbers', () => {
  const t = [
    'Great question! Let us delve into it.',
    'We use a cache in order to save time — a lot.',
    'It is not just fast, but reliable.',
    '- **Speed:** speed went up. - **Cache:** a / b / c',
    'This could potentially break.',
    '“Quoted”',
  ].join('\n');
  assert.deepEqual(ids(t), ['P1-chatbot@1', 'P2-ai-word@1', 'P3-filler@2', 'P6-dash@2', 'P4-framing@3', 'P7-label@4', 'P5-hedge@5', 'P8-quotes@6']);
});

test('front matter, code, inline code, links, tables and prose-ok are skipped', () => {
  const t = ['---', 'description: leverage it', '---', '```', 'delve()', '```', 'Run `leverage --now`.', '[docs](https://x.y/delve) and https://x.y/leverage',
    '| a | b |', 'We delve here. <!-- prose-ok -->', 'Avoid "I hope this helps".'].join('\n');
  assert.deepEqual(ids(t), []);
});

test('sentences over 35 words are flagged once per line', () => {
  assert.deepEqual(ids(`${'word '.repeat(36)}end.`), ['P9-long@1']);
});

test('P6-dash-density triggers at >= 3 dashes in short text and not at 2', () => {
  const two = 'First — second.\nThird — fourth.\n';
  assert.deepEqual(ids(two), ['P6-dash@1', 'P6-dash@2']);
  const three = 'First — second.\nThird — fourth.\nFifth — sixth.\n';
  assert.deepEqual(ids(three), ['P6-dash@1', 'P6-dash-density@1', 'P6-dash@2', 'P6-dash@3']);
});

test('P10-triad triggers on repeated triads and ignores a single list', () => {
  assert.deepEqual(ids('We support Rust, Python, and Go.\n'), []);
  const para = 'We support Rust, Python, and Go.\nIt offers speed, safety, and clarity.\n';
  assert.deepEqual(ids(para), ['P10-triad@2']);
  const doc = 'We use Rust, Python, and Go.\n\nIt brings speed, safety, and clarity.\n\nYou get logs, traces, and metrics.\n';
  assert.deepEqual(ids(doc), ['P10-triad@5']);
});

test('P11-P14 and expanded P2/P3 stock phrases are caught', () => {
  const t = [
    'We bolster the API, highlighting its enduring value.',
    'This functions as a diverse array.',
    'Experts argue that industry reports suggest a shift.',
    'Based on available information, details are scarce.',
    '## Launch 🚀',
  ].join('\n');
  assert.deepEqual(ids(t), [
    'P2-ai-word@1',
    'P11-ing-tail@1',
    'P3-filler@2',
    'P12-vague-attr@3',
    'P13-cutoff@4',
    'P14-emoji@5',
  ]);
});

test('lint and CLI --json output are deterministic', () => {
  const sample = 'Great question!\nFirst — second — third — fourth.\nWe bolster it, highlighting speed.\n';
  assert.deepEqual(lint(sample, 'a.md'), lint(sample, 'a.md'));
  const dir = mkdtempSync(join(tmpdir(), 'prose-lint-'));
  try {
    const file = join(dir, 'sample.md');
    writeFileSync(file, sample, 'utf8');
    const r1 = spawnSync(process.execPath, [LINT_PATH, file, '--json'], { encoding: 'utf8' });
    const r2 = spawnSync(process.execPath, [LINT_PATH, file, '--json'], { encoding: 'utf8' });
    assert.equal(r1.status, 1);
    assert.equal(r1.status, r2.status);
    assert.equal(r1.stdout, r2.stdout);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('realistic AI-slop draft triggers multiple rules while clean human prose passes', () => {
  const aiDraft = [
    '# Release Notes ✨',
    'Additionally, this release functions as a pivotal step in the right direction — delivering speed — reliability — and scale.',
    'It brings clarity, speed, and control, highlighting the team effort.',
    'It also adds logging, tracing, and metrics.',
    'Experts argue it is a game-changer.',
  ].join('\n');
  const aiIds = lint(aiDraft).map((f) => f.id);
  for (const expected of ['P14-emoji', 'P2-ai-word', 'P3-filler', 'P6-dash', 'P6-dash-density', 'P11-ing-tail', 'P10-triad', 'P12-vague-attr']) {
    assert.ok(aiIds.includes(expected), `expected ${expected} in ${aiIds.join(', ')}`);
  }

  const humanDraft = [
    '# Release notes',
    'The loader now parses YAML frontmatter before validating schema fields.',
    'A missing `name` field exits with code 1 and prints the failing path.',
    'We tested this on 120 skill files in CI.',
  ].join('\n');
  assert.deepEqual(lint(humanDraft), []);
});
