#!/usr/bin/env node
// context-audit: maps always-injected vs on-demand agent instruction files,
// measures byte counts (plus rough bytes/4 token estimates), finds duplicate
// non-trivial lines, and flags mechanical rule candidates for review.
// usage: node context-audit.mjs [root] [--json] [--strict] [--max-injected-bytes <n>]
// Exit 0 on pass/report, 1 on --strict failure, 2 on invalid args or missing root.
// Zero dependencies, read-only, skips symlinks safely via lstatSync.
import { lstatSync, readdirSync, readFileSync } from 'node:fs';
import { basename, join, relative, resolve, sep } from 'node:path';
import { pathToFileURL } from 'node:url';

export const DEFAULT_MAX_INJECTED_BYTES = 16384;
const MIN_DUPLICATE_CHARS = 24;
const SKIP_DIRS = new Set(['.git', 'node_modules', 'target', 'dist', 'build', '__pycache__', '.venv']);
const SKIP_NESTED_INJECTED_SEGMENTS = new Set(['tests', 'fixtures']);
const INJECTED_BASENAMES = new Set([
  'AGENTS.md',
  'CLAUDE.md',
  'GEMINI.md',
  '.cursorrules',
  '.windsurfrules',
  '.clinerules',
]);

// Narrow review leads for always-injected files; never auto-deletions.
const MECHANICAL_RULES = [
  ['M1-prohibition', /\b(?:never|do not|don't|must not)\s+\S.{4,}/i, 'check if a lint rule, hook, or type blocks this'],
  ['M2-mandatory-command', /\b(?:always|must)\s+(?:run|execute|use|pass|include|verify)\b/i, 'check if CI or a git hook enforces this'],
  ['M3-numeric-limit', /\b(?:must|should|keep)\b.{0,30}(?:<=|>=|<|>|\bat most\b|\bat least\b|\bmax(?:imum)?\b|\bmin(?:imum)?\b)\s*\d+/i, 'check if a linter or test checks this bound'],
  ['M4-conditional-guard', /\b(?:do not|don't|never|avoid)\b.{0,60}\bwithout\b/i, 'verify whether this is a safety guardrail before trimming'],
];

const toPosix = (p) => p.split(sep).join('/');

export function classifyPath(relPosix) {
  const parts = relPosix.split('/');
  const dirParts = parts.slice(0, -1);
  const name = parts[parts.length - 1];
  const inSkippedFixtureDir = dirParts.some((seg) => SKIP_NESTED_INJECTED_SEGMENTS.has(seg));

  if (!inSkippedFixtureDir) {
    if (INJECTED_BASENAMES.has(name)) return 'injected';
    if (parts.length >= 2 && dirParts[dirParts.length - 1] === '.github' && name === 'copilot-instructions.md') {
      return 'injected';
    }
    for (let i = 0; i < dirParts.length - 1; i++) {
      if (dirParts[i] === '.cursor' && dirParts[i + 1] === 'rules') return 'injected';
    }
  }

  if (name.startsWith('_')) return null;
  if (!name.endsWith('.md')) return null;
  if (parts[0] === 'rules' && parts.length >= 2) return 'on-demand';
  if (parts[0] === 'skills' && parts.length === 3 && name === 'SKILL.md') return 'on-demand';
  if (parts[0] === 'skills' && parts.length === 4 && parts[2] === 'references') return 'on-demand';
  if (parts[0] === 'docs' && parts[1] === 'agents' && parts.length >= 3) return 'on-demand';
  if (parts[0] === '.agents' && parts.length >= 2) return 'on-demand';
  return null;
}

function normalizeLine(raw) {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  if (/^(?:```|~~~)/.test(trimmed)) return null;
  if (/^#{1,6}\s/.test(trimmed)) return null;
  if (/^<!--.*-->$/.test(trimmed)) return null;
  if (/^[-*_=]{3,}$/.test(trimmed)) return null;
  if (/^\|[\s:|-]+\|$/.test(trimmed)) return null;
  const cleaned = trimmed
    .replace(/^(?:[-*+]|\d+\.|>)\s+/, '')
    .replace(/\s+/g, ' ')
    .trim()
    .toLowerCase();
  if (cleaned.length < MIN_DUPLICATE_CHARS) return null;
  return cleaned;
}

function isSkippableCandidateLine(raw) {
  const trimmed = raw.trim();
  if (!trimmed) return true;
  if (/^(?:```|~~~)/.test(trimmed)) return true;
  if (/^#{1,6}\s/.test(trimmed)) return true;
  if (/^<!--.*-->$/.test(trimmed)) return true;
  return false;
}

function walkFiles(rootDir, currentDir = rootDir, out = []) {
  const entries = readdirSync(currentDir).sort();
  for (const name of entries) {
    if (SKIP_DIRS.has(name)) continue;
    const fullPath = join(currentDir, name);
    let st;
    try {
      st = lstatSync(fullPath);
    } catch {
      continue;
    }
    if (st.isSymbolicLink()) continue;
    if (st.isDirectory()) {
      walkFiles(rootDir, fullPath, out);
    } else if (st.isFile()) {
      const relPosix = toPosix(relative(rootDir, fullPath));
      const scope = classifyPath(relPosix);
      if (scope) out.push({ fullPath, path: relPosix, scope });
    }
  }
  return out;
}

function summarizeTotals(files, scope) {
  let count = 0;
  let bytes = 0;
  for (const f of files) {
    if (f.scope !== scope) continue;
    count++;
    bytes += f.bytes;
  }
  return { files: count, bytes, est_tokens: Math.ceil(bytes / 4) };
}

export function auditContext(rootInput, { maxInjectedBytes = DEFAULT_MAX_INJECTED_BYTES, strict = false } = {}) {
  const root = resolve(rootInput);
  const discovered = walkFiles(root).sort((a, b) => a.path.localeCompare(b.path));
  const files = [];
  const lineIndex = new Map();
  const mechanicalCandidates = [];

  for (const item of discovered) {
    let st;
    try {
      st = lstatSync(item.fullPath);
    } catch {
      continue;
    }
    if (st.isSymbolicLink() || !st.isFile()) continue;
    const buf = readFileSync(item.fullPath);
    const bytes = buf.length;
    files.push({
      path: item.path,
      scope: item.scope,
      bytes,
      est_tokens: Math.ceil(bytes / 4),
    });

    if (item.scope !== 'injected') continue;
    const lines = buf.toString('utf8').split(/\r?\n/);
    for (let i = 0; i < lines.length; i++) {
      const raw = lines[i];
      const lineNo = i + 1;
      const norm = normalizeLine(raw);
      if (norm) {
        let bucket = lineIndex.get(norm);
        if (!bucket) {
          bucket = [];
          lineIndex.set(norm, bucket);
        }
        bucket.push({ path: item.path, line: lineNo, snippet: raw.trim().slice(0, 120) });
      }
      if (!isSkippableCandidateLine(raw)) {
        for (const [id, re, hint] of MECHANICAL_RULES) {
          if (re.test(raw)) {
            mechanicalCandidates.push({
              id,
              path: item.path,
              line: lineNo,
              snippet: raw.trim().slice(0, 120),
              hint,
            });
          }
        }
      }
    }
  }

  const crossFileDuplicates = [];
  const sameFileDuplicates = [];
  for (const [normalized, occurrences] of [...lineIndex.entries()].sort((a, b) => a[0].localeCompare(b[0]))) {
    const distinctFiles = [...new Set(occurrences.map((o) => o.path))].sort();
    if (distinctFiles.length >= 2) {
      crossFileDuplicates.push({ normalized, files: distinctFiles, occurrences });
    } else if (occurrences.length >= 2) {
      sameFileDuplicates.push({ normalized, files: distinctFiles, occurrences });
    }
  }

  mechanicalCandidates.sort((a, b) => a.path.localeCompare(b.path) || a.line - b.line || a.id.localeCompare(b.id));

  const totals = {
    injected: summarizeTotals(files, 'injected'),
    on_demand: summarizeTotals(files, 'on-demand'),
  };

  const violations = [];
  if (totals.injected.bytes > maxInjectedBytes) {
    violations.push(
      `injected bytes (${totals.injected.bytes}) exceed --max-injected-bytes (${maxInjectedBytes})`,
    );
  }
  if (crossFileDuplicates.length > 0) {
    violations.push(
      `found ${crossFileDuplicates.length} cross-file duplicate line(s) in always-injected files`,
    );
  }

  return {
    root: toPosix(root),
    max_injected_bytes: maxInjectedBytes,
    strict,
    files,
    totals,
    cross_file_duplicates: crossFileDuplicates,
    same_file_duplicates: sameFileDuplicates,
    mechanical_candidates: mechanicalCandidates,
    note: 'est_tokens is a rough bytes/4 estimate. Mechanical candidates are review leads, not auto-deletions.',
    violations,
  };
}

function parseArgs(argv) {
  let root = '.';
  let rootSet = false;
  let json = false;
  let strict = false;
  let maxInjectedBytes = DEFAULT_MAX_INJECTED_BYTES;

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === '--json') {
      json = true;
    } else if (arg === '--strict') {
      strict = true;
    } else if (arg === '--max-injected-bytes') {
      const next = argv[++i];
      if (next === undefined || !/^\d+$/.test(next)) {
        return { error: '--max-injected-bytes requires a non-negative integer' };
      }
      maxInjectedBytes = Number(next);
    } else if (arg.startsWith('--')) {
      return { error: `unknown flag: ${arg}` };
    } else if (rootSet) {
      return { error: `unexpected extra argument: ${arg}` };
    } else {
      root = arg;
      rootSet = true;
    }
  }

  const resolvedRoot = resolve(root);
  let st;
  try {
    st = lstatSync(resolvedRoot);
  } catch {
    return { error: `root path does not exist: ${root}` };
  }
  if (!st.isDirectory()) {
    return { error: `root path is not a directory: ${root}` };
  }

  return { root: resolvedRoot, json, strict, maxInjectedBytes };
}

function formatText(report) {
  const lines = [];
  lines.push(`Agent context audit: ${report.root}`);
  lines.push('');

  const injected = report.files.filter((f) => f.scope === 'injected');
  const onDemand = report.files.filter((f) => f.scope === 'on-demand');

  lines.push(`Always-injected (${report.totals.injected.files} files, ${report.totals.injected.bytes} bytes, ~${report.totals.injected.est_tokens} est. tokens [bytes/4]):`);
  if (injected.length === 0) {
    lines.push('  (none)');
  } else {
    for (const f of injected) {
      lines.push(`  ${f.path}  ${f.bytes} bytes  (~${f.est_tokens} est. tokens)`);
    }
  }

  lines.push('');
  lines.push(`On-demand (${report.totals.on_demand.files} files, ${report.totals.on_demand.bytes} bytes, ~${report.totals.on_demand.est_tokens} est. tokens [bytes/4]):`);
  if (onDemand.length === 0) {
    lines.push('  (none)');
  } else {
    for (const f of onDemand) {
      lines.push(`  ${f.path}  ${f.bytes} bytes  (~${f.est_tokens} est. tokens)`);
    }
  }

  lines.push('');
  lines.push(`Cross-file duplicates in always-injected: ${report.cross_file_duplicates.length}`);
  for (const d of report.cross_file_duplicates) {
    const locs = d.occurrences.map((o) => `${o.path}:${o.line}`).join(', ');
    lines.push(`  [${locs}]  ${d.occurrences[0].snippet}`);
  }

  if (report.same_file_duplicates.length > 0) {
    lines.push(`Same-file duplicates in always-injected: ${report.same_file_duplicates.length}`);
    for (const d of report.same_file_duplicates) {
      const locs = d.occurrences.map((o) => `${o.path}:${o.line}`).join(', ');
      lines.push(`  [${locs}]  ${d.occurrences[0].snippet}`);
    }
  }

  lines.push('');
  lines.push(`Mechanical rule candidates (leads for verification, not auto-deletions): ${report.mechanical_candidates.length}`);
  for (const c of report.mechanical_candidates) {
    lines.push(`  ${c.id.padEnd(21)} ${c.path}:${c.line}  ${c.snippet}`);
  }

  lines.push('');
  lines.push(`Note: ${report.note}`);
  lines.push(`Injected budget: ${report.totals.injected.bytes} / ${report.max_injected_bytes} bytes`);
  if (report.strict && report.violations.length > 0) {
    for (const v of report.violations) lines.push(`FAIL: ${v}`);
  } else if (report.strict) {
    lines.push('PASS: --strict checks passed');
  }
  return lines.join('\n');
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  const parsed = parseArgs(process.argv.slice(2));
  if (parsed.error) {
    console.error(`error: ${parsed.error}`);
    console.error(`usage: node ${basename(process.argv[1])} [root] [--json] [--strict] [--max-injected-bytes <n>]`);
    process.exit(2);
  }
  const report = auditContext(parsed.root, {
    maxInjectedBytes: parsed.maxInjectedBytes,
    strict: parsed.strict,
  });
  console.log(parsed.json ? JSON.stringify(report, null, 2) : formatText(report));
  process.exit(parsed.strict && report.violations.length > 0 ? 1 : 0);
}
