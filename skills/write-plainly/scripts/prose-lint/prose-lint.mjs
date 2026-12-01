#!/usr/bin/env node
// prose-lint: flags the word-level tells of machine-written prose in Markdown and text files.
// usage: node prose-lint.mjs <files or dirs...> [--json]
// Skips front matter, fenced code, inline code and URLs. A line containing `prose-ok` is skipped. Exit 1 on FAIL.
// shortcut: one sentence per line is assumed for P9; hard-wrapped paragraphs are measured line by line.
import { readFileSync, readdirSync, statSync } from 'node:fs';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

const words = (list) => new RegExp(`\\b(?:${list.join('|')})\\b`, 'i');
const RULES = [
  ['P1-chatbot', 'FAIL', /\bI hope this helps\b|\bgreat question\b|you're absolutely right|\bcertainly!|\bof course!|\bas an AI\b|\blet me know if you\b|\bhappy to help\b/i, 'chatbot phrase'],
  ['P2-ai-word', 'WARN', words([
    'delve[sd]?', 'pivotal', 'tapestry', 'testament', 'underscores?', 'showcas(?:e|es|ing)', 'fostering', 'garner',
    'interplay', 'intricate', 'vibrant', 'seamless(?:ly)?', 'leverag(?:e|es|ing)', 'utiliz(?:e|es|ing)', 'facilitat(?:e|es|ing)',
    'elevate', 'empower(?:s|ing)?', 'unlock(?:s|ing)?', 'game-?changer', 'cutting-edge', 'groundbreaking', 'realm', 'embark',
    'holistic', 'synergy', 'paradigm', 'boasts', 'additionally', 'bolster(?:s|ed|ing)?', 'deep dive', 'enduring',
    'enhanc(?:e|es|ing)', 'exemplif(?:y|ies|ying)', 'meticulous(?:ly)?', 'nestled', 'renowned', 'breathtaking', 'must-visit',
    'stunning', 'profound(?:ly)?', 'quietly', 'indelible',
  ]), 'AI vocabulary: use the plain word'],
  ['P3-filler', 'WARN', /\bin order to\b|\bdue to the fact that\b|\bit is (?:important|worth) (?:to note|noting) that\b|\bit's worth noting\b|\bserves as\b|\bstands as\b|\bat the end of the day\b|\bin today's\b|\bfunctions as\b|\boperates as\b|\bsetting the stage for\b|\bevolving landscape\b|\bindelible mark\b|\bcontinues to thrive\b|\bthe future looks bright\b|\bexciting times ahead\b|\bstep in the right direction\b|\bin the heart of\b|\bdiverse array\b|\bhere's the thing\b|\bthe hard part is\b/i, 'filler: cut it or say "to" / "because" / "is"'],
  ['P4-framing', 'WARN', /\bnot (?:just|only|merely) [^.;]{1,60}?,? but\b|\bplays? an? (?:crucial|key|vital|pivotal|important) role\b/i, 'framing device: state the point'],
  ['P5-hedge', 'WARN', /\b(?:could|might|may) (?:potentially|possibly)\b|\bpotentially could\b/i, 'stacked hedge: one is enough'],
  ['P6-dash', 'WARN', /—| – /, 'em dash: use a period or comma'],
  // A label that repeats in its own line ("**Speed:** speed improved") is the tell; a label heading a terse list is not.
  ['P7-label', 'WARN', /^\s*(?:[-*+]|\d+\.)\s+\*\*([A-Za-z]{4,})[^*]{0,36}(?::\*\*|\*\*:).*\b\1/i, 'bold label restated in its line: write it as a sentence'],
  ['P8-quotes', 'WARN', /[“”‘’]/, 'curly quotes: use straight quotes'],
  ['P11-ing-tail', 'WARN', /,\s+(?:highlighting|underscoring|emphasizing|ensuring|reflecting|symbolizing|contributing to|cultivating|fostering|encompassing|showcasing)\b/i, 'shallow -ing tail: state the concrete effect'],
  ['P12-vague-attr', 'WARN', /\b(?:experts|observers|critics|researchers|analysts)\s+(?:argue|believe|cite|suggest|note|say)\b|\bindustry reports\s+(?:suggest|show|indicate)\b|\bseveral publications\b|\bsome (?:critics|experts|observers)\s+(?:argue|say|believe)\b/i, 'vague attribution: name the source or cut'],
  ['P13-cutoff', 'WARN', /\b(?:while specific details are limited|as of my (?:last )?(?:knowledge )?cutoff|up to my last training|based on available information)\b/i, 'knowledge-limit disclaimer: state what is missing or verify'],
  ['P14-emoji', 'WARN', /^\s*(?:#{1,6}\s+|[-*+]\s+).*[\u{1F300}-\u{1FAFF}\u{2600}-\u{27BF}]/u, 'decorative emoji in heading or bullet'],
];
const MAX_WORDS = 35;
const TRIAD_RE = /\b[A-Za-z][A-Za-z'-]{1,24}(?:\s+[A-Za-z][A-Za-z'-]{1,24}){0,2},\s+[A-Za-z][A-Za-z'-]{1,24}(?:\s+[A-Za-z][A-Za-z'-]{1,24}){0,2},\s+and\s+[A-Za-z][A-Za-z'-]{1,24}(?:\s+[A-Za-z][A-Za-z'-]{1,24}){0,2}\b/gi;

export function lint(text, file = '') {
  const out = [];
  const lines = text.replace(/\r\n/g, '\n').split('\n');
  let fence = false, front = lines[0] === '---';
  let dashCount = 0, wordCount = 0, firstDashLine = 0;
  let paragraphTriads = 0, docTriads = 0;
  lines.forEach((raw, i) => {
    if (front) { if (i > 0 && raw === '---') front = false; return; }
    if (/^\s*(```|~~~)/.test(raw)) { fence = !fence; paragraphTriads = 0; return; }
    if (fence || raw.includes('prose-ok')) return;
    if (/^\s*$/.test(raw) || /^\s*#{1,6}\s+/.test(raw)) paragraphTriads = 0;
    // Quoted text is a mention ("avoid \"delve\""), not a use.
    const l = raw.replace(/`[^`]*`/g, '``').replace(/"[^"]*"/g, '""').replace(/\]\([^)]*\)|https?:\/\/\S+/g, ']');
    const dashes = l.match(/—| – /g);
    if (dashes) {
      dashCount += dashes.length;
      if (!firstDashLine) firstDashLine = i + 1;
    }
    wordCount += l.split(/\s+/).filter((w) => /\w/.test(w)).length;
    for (const [id, severity, re, msg] of RULES) if (re.test(l)) out.push({ id, severity, file, line: i + 1, msg, text: raw.trim() });
    if (/^\s*\|/.test(l)) return; // table rows are not sentences
    if (!/^\s*(?:[-*+]|\d+\.|#{1,6})\s+/.test(l)) {
      const triads = l.match(TRIAD_RE);
      if (triads) {
        paragraphTriads += triads.length;
        docTriads += triads.length;
        if (paragraphTriads >= 2 || docTriads >= 3) {
          out.push({ id: 'P10-triad', severity: 'WARN', file, line: i + 1, msg: 'repeated rule-of-three list: vary sentence structure', text: raw.trim() });
        }
      }
    }
    for (const s of l.split(/(?<=[.!?])\s+/)) {
      const n = s.split(/\s+/).filter((w) => /\w/.test(w)).length;
      if (n > MAX_WORDS) { out.push({ id: 'P9-long', severity: 'WARN', file, line: i + 1, msg: `${n}-word sentence: split it`, text: s.trim() }); break; }
    }
  });
  if (dashCount >= 3 && (wordCount < 500 || (dashCount * 1000) / wordCount > 2)) {
    out.push({ id: 'P6-dash-density', severity: 'WARN', file, line: firstDashLine, msg: `em-dash density: ${dashCount} in ${wordCount} words (${((dashCount * 1000) / Math.max(wordCount, 1)).toFixed(1)}/1k)`, text: '' });
  }
  return out.sort((a, b) => a.line - b.line);
}

const files = (p) => (statSync(p).isDirectory()
  ? readdirSync(p, { recursive: true }).map((f) => join(p, f)).filter((f) => /\.(?:md|mdx|txt)$/i.test(f) && !/node_modules|[\\/]\./.test(f))
  : [p]).sort();

if (import.meta.url === pathToFileURL(process.argv[1]).href) {
  const args = process.argv.slice(2), json = args.includes('--json');
  const targets = args.filter((a) => a !== '--json');
  if (!targets.length) { console.error('usage: prose-lint.mjs <files or dirs...> [--json]'); process.exit(2); }
  const all = targets.flatMap(files).flatMap((p) => lint(readFileSync(p, 'utf8'), p));
  if (json) console.log(JSON.stringify(all, null, 2));
  else {
    for (const s of ['FAIL', 'WARN']) for (const x of all.filter((x) => x.severity === s)) console.log(`${s} ${x.id.padEnd(12)} ${x.file}:${x.line}  ${x.msg}  | ${x.text.slice(0, 70)}`);
    console.log(`${all.length} findings, ${all.filter((x) => x.severity === 'FAIL').length} FAIL. Words only: empty or vague sentences still need a read-through.`);
  }
  process.exit(all.some((x) => x.severity === 'FAIL') ? 1 : 0);
}
