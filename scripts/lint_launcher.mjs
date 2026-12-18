#!/usr/bin/env node
/**
 * Zero-dependency static linter for apps/launcher/src JavaScript & JSX (#325).
 *
 * Rules:
 *   - no-empty-catch: empty or comment-only catch blocks (unless `// ignore:` or `// lint-ignore:`)
 *   - no-debugger: `debugger` statements
 *   - no-unsafe-eval: `eval(...)`, `new Function(...)`, or `dangerouslySetInnerHTML`
 *   - no-var: `var` declarations
 *   - eqeqeq-null: loose `==` / `!=` (except `== null` / `!= null`)
 *
 * Ratcheted rules (#327, baseline in scripts/lint-baseline.json, counts only go down):
 *   - no-module-mock: vi.mock / vi.doMock / jest.mock / mock.module in tests
 *   - colocated-test: every logic `*.js` module has a sibling `*.test.js`
 *   - component-filename: a PascalCase `*.jsx` file exports the component it is named after
 *   - raw-color / raw-size: colors, font sizes and radii written inline instead of as styles.css tokens
 *
 * Suppression: `// lint-ignore: <rule> — <reason>` on the same line or line immediately above.
 * `--update-baseline` lowers the recorded counts to today's (it never raises one).
 */

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const BASELINE_PATH = path.join(HERE, "lint-baseline.json");

const REGEX_PREV_PUNCT = new Set([
  "=", "(", "[", "{", ",", ";", ":", "!", "&", "|", "?", "+", "-", "*", "%",
  "^", "~", "<", ">", "==", "!=", "===", "!==", "<=", ">=", "&&", "||", "??",
  "=>", "++", "--", "+=", "-=", "*=", "/=", "%=",
]);

const REGEX_PREV_KEYWORDS = new Set([
  "return", "case", "throw", "typeof", "void", "delete", "in", "of", "new",
  "else", "do", "yield", "await",
]);

function isIdentStart(ch) {
  return (ch >= "a" && ch <= "z") || (ch >= "A" && ch <= "Z") || ch === "_" || ch === "$";
}

function isIdentPart(ch) {
  return isIdentStart(ch) || (ch >= "0" && ch <= "9");
}

function isDigit(ch) {
  return ch >= "0" && ch <= "9";
}

/**
 * Tokenize JS/JSX source into code tokens and comments, skipping string/template/regex bodies.
 * shortcut: JSX text nodes are tokenized loosely as identifiers/punct; none of the 5 rules
 * match normal JSX text except `dangerouslySetInnerHTML` which is intentionally caught.
 */
export function tokenize(source) {
  const tokens = [];
  const comments = [];
  const strings = []; // text of every string and template chunk, for the design-token rules
  let i = 0;
  let line = 1;
  let col = 1;
  const len = source.length;
  // Stack of brace depths for template literal `${ ... }` interpolation.
  const templateBraceStack = [];

  const advance = () => {
    const ch = source[i++];
    if (ch === "\n") {
      line++;
      col = 1;
    } else {
      col++;
    }
    return ch;
  };

  const canStartRegex = () => {
    if (tokens.length === 0) return true;
    const prev = tokens[tokens.length - 1];
    if (prev.type === "punct") return REGEX_PREV_PUNCT.has(prev.value);
    if (prev.type === "ident") return REGEX_PREV_KEYWORDS.has(prev.value);
    return false;
  };

  while (i < len) {
    const ch = source[i];

    // Whitespace
    if (ch === " " || ch === "\t" || ch === "\r" || ch === "\n") {
      advance();
      continue;
    }

    const startLine = line;
    const startCol = col;

    // Single-line comment
    if (ch === "/" && source[i + 1] === "/") {
      let text = "";
      advance();
      advance();
      while (i < len && source[i] !== "\n") {
        text += advance();
      }
      comments.push({ line: startLine, col: startCol, text: text.trim() });
      continue;
    }

    // Multi-line comment
    if (ch === "/" && source[i + 1] === "*") {
      let text = "";
      advance();
      advance();
      while (i < len && !(source[i] === "*" && source[i + 1] === "/")) {
        text += advance();
      }
      if (i < len) {
        advance();
        advance();
      }
      comments.push({ line: startLine, col: startCol, text: text.trim() });
      continue;
    }

    // String literal
    if (ch === "'" || ch === '"') {
      const quote = advance();
      const textStart = i;
      while (i < len && source[i] !== quote) {
        if (source[i] === "\\") {
          advance();
          if (i < len) advance();
        } else {
          advance();
        }
      }
      strings.push({ text: source.slice(textStart, i), line: startLine });
      if (i < len) advance();
      tokens.push({ type: "string", value: quote, line: startLine, col: startCol });
      continue;
    }

    // Template literal
    if (ch === "`") {
      advance();
      scanTemplateChunk();
      continue;
    }

    // Closing brace that resumes a template literal
    if (ch === "}" && templateBraceStack.length > 0 && templateBraceStack[templateBraceStack.length - 1] === 0) {
      templateBraceStack.pop();
      advance();
      scanTemplateChunk();
      continue;
    }

    // Regex literal
    if (ch === "/" && canStartRegex()) {
      advance();
      let inClass = false;
      while (i < len && source[i] !== "\n") {
        const c = advance();
        if (c === "\\") {
          if (i < len) advance();
        } else if (c === "[") {
          inClass = true;
        } else if (c === "]") {
          inClass = false;
        } else if (c === "/" && !inClass) {
          break;
        }
      }
      while (i < len && isIdentStart(source[i])) {
        advance();
      }
      tokens.push({ type: "regex", value: "/.../", line: startLine, col: startCol });
      continue;
    }

    // Identifier / keyword
    if (isIdentStart(ch)) {
      let val = "";
      while (i < len && isIdentPart(source[i])) {
        val += advance();
      }
      tokens.push({ type: "ident", value: val, line: startLine, col: startCol });
      continue;
    }

    // Number literal
    if (isDigit(ch)) {
      let val = "";
      while (i < len && (isIdentPart(source[i]) || source[i] === ".")) {
        val += advance();
      }
      tokens.push({ type: "number", value: val, line: startLine, col: startCol });
      continue;
    }

    // Multi-char operators (longest first)
    const three = source.slice(i, i + 3);
    if (three === "===" || three === "!==" || three === "..." || three === ">>>") {
      advance(); advance(); advance();
      tokens.push({ type: "punct", value: three, line: startLine, col: startCol });
      continue;
    }

    const two = source.slice(i, i + 2);
    if (
      two === "==" || two === "!=" || two === "<=" || two === ">=" ||
      two === "&&" || two === "||" || two === "??" || two === "=>" ||
      two === "++" || two === "--" || two === "+=" || two === "-=" ||
      two === "*=" || two === "/=" || two === "%=" || two === "?."
    ) {
      advance(); advance();
      tokens.push({ type: "punct", value: two, line: startLine, col: startCol });
      continue;
    }

    // Track brace depth inside template interpolations
    if (ch === "{" && templateBraceStack.length > 0) {
      templateBraceStack[templateBraceStack.length - 1]++;
    } else if (ch === "}" && templateBraceStack.length > 0) {
      templateBraceStack[templateBraceStack.length - 1]--;
    }

    advance();
    tokens.push({ type: "punct", value: ch, line: startLine, col: startCol });
  }

  function scanTemplateChunk() {
    const chunkLine = line;
    const chunkCol = col;
    const chunkStart = i;
    while (i < len) {
      const c = source[i];
      if (c === "\\") {
        advance();
        if (i < len) advance();
      } else if (c === "`") {
        strings.push({ text: source.slice(chunkStart, i), line: chunkLine });
        advance();
        tokens.push({ type: "string", value: "`", line: chunkLine, col: chunkCol });
        return;
      } else if (c === "$" && source[i + 1] === "{") {
        strings.push({ text: source.slice(chunkStart, i), line: chunkLine });
        advance();
        advance();
        templateBraceStack.push(0);
        return;
      } else {
        advance();
      }
    }
  }

  return { tokens, comments, strings };
}

function buildSuppressionMap(comments) {
  const map = new Map();
  const re = /^lint-ignore:\s*([a-z0-9-]+)\s*(?:—|-|:)\s*(.+)$/i;
  for (const c of comments) {
    const m = re.exec(c.text);
    if (m && m[2].trim().length > 0) {
      const rule = m[1].toLowerCase();
      for (const targetLine of [c.line, c.line + 1]) {
        if (!map.has(targetLine)) map.set(targetLine, new Set());
        map.get(targetLine).add(rule);
      }
    }
  }
  return map;
}

function isPropertyAccessOrKey(tokens, idx) {
  const prev = idx > 0 ? tokens[idx - 1] : null;
  const next = idx + 1 < tokens.length ? tokens[idx + 1] : null;
  if (prev && prev.type === "punct" && (prev.value === "." || prev.value === "?.")) {
    return true;
  }
  if (next && next.type === "punct" && next.value === ":") {
    // Only treat as object key when preceded by `{`, `,`, or `{` context, not `case` / ternary.
    if (prev && prev.type === "punct" && (prev.value === "{" || prev.value === ",")) {
      return true;
    }
  }
  return false;
}

/**
 * Lint a single JS/JSX source string and return an array of findings.
 */
export function lintSource(source, filePath = "<input>") {
  const { tokens, comments } = tokenize(source);
  const suppressions = buildSuppressionMap(comments);
  const findings = [];

  const report = (rule, tok, message) => {
    const suppressed = suppressions.get(tok.line);
    if (suppressed && suppressed.has(rule)) return;
    findings.push({ file: filePath, line: tok.line, col: tok.col, rule, message });
  };

  for (let idx = 0; idx < tokens.length; idx++) {
    const tok = tokens[idx];
    const prev = idx > 0 ? tokens[idx - 1] : null;
    const next = idx + 1 < tokens.length ? tokens[idx + 1] : null;

    // 1. no-debugger
    if (tok.type === "ident" && tok.value === "debugger" && !isPropertyAccessOrKey(tokens, idx)) {
      report("no-debugger", tok, "Remove `debugger` statement");
      continue;
    }

    // 2. no-var
    if (tok.type === "ident" && tok.value === "var" && !isPropertyAccessOrKey(tokens, idx)) {
      report("no-var", tok, "Use `const` or `let` instead of `var`");
      continue;
    }

    // 3. no-unsafe-eval
    if (tok.type === "ident" && tok.value === "eval" && !isPropertyAccessOrKey(tokens, idx)) {
      if (next && next.type === "punct" && next.value === "(") {
        report("no-unsafe-eval", tok, "Avoid `eval(...)`");
        continue;
      }
    }
    if (tok.type === "ident" && tok.value === "Function") {
      if (prev && prev.type === "ident" && prev.value === "new" && next && next.type === "punct" && next.value === "(") {
        report("no-unsafe-eval", prev, "Avoid `new Function(...)`");
        continue;
      }
    }
    if (tok.type === "ident" && tok.value === "dangerouslySetInnerHTML") {
      report("no-unsafe-eval", tok, "Avoid `dangerouslySetInnerHTML`");
      continue;
    }

    // 4. eqeqeq-null
    if (tok.type === "punct" && (tok.value === "==" || tok.value === "!=")) {
      const prevIsNull = prev && prev.type === "ident" && prev.value === "null";
      const nextIsNull = next && next.type === "ident" && next.value === "null";
      if (!prevIsNull && !nextIsNull) {
        report("eqeqeq-null", tok, `Use \`${tok.value}=\` instead of \`${tok.value}\` (except for \`null\` checks)`);
      }
      continue;
    }

    // 5. no-empty-catch
    if (tok.type === "ident" && tok.value === "catch" && !isPropertyAccessOrKey(tokens, idx)) {
      let j = idx + 1;
      // Optional `(err)` parameter list
      if (j < tokens.length && tokens[j].type === "punct" && tokens[j].value === "(") {
        let depth = 1;
        j++;
        while (j < tokens.length && depth > 0) {
          if (tokens[j].type === "punct" && tokens[j].value === "(") depth++;
          else if (tokens[j].type === "punct" && tokens[j].value === ")") depth--;
          j++;
        }
      }
      if (
        j + 1 < tokens.length &&
        tokens[j].type === "punct" && tokens[j].value === "{" &&
        tokens[j + 1].type === "punct" && tokens[j + 1].value === "}"
      ) {
        const openBrace = tokens[j];
        const closeBrace = tokens[j + 1];
        const hasReasonedComment = comments.some(
          (c) =>
            c.line >= openBrace.line &&
            c.line <= closeBrace.line &&
            /^(?:ignore|lint-ignore):/i.test(c.text)
        );
        if (!hasReasonedComment) {
          report("no-empty-catch", tok, "Empty `catch` block swallows errors; handle it or add `// ignore: <reason>`");
        }
      }
    }
  }

  return findings;
}

// ---------------------------------------------------------------------------------------------
// Ratcheted rules (#327): structure and design-token rules rolled out by baseline.
//
// A rule that already has findings records its count per file in scripts/lint-baseline.json. A file may
// never exceed its count (a new file: zero), and a file under its count fails too until the baseline is
// lowered with `--update-baseline`, so the number only goes down. A rule with no entry is an error at the
// first finding. The same file and rules of thought drive scripts/agent_lint.py.
// ---------------------------------------------------------------------------------------------

export const RATCHET_RULES = [
  "no-module-mock",
  "colocated-test",
  "component-filename",
  "raw-color",
  "raw-size",
];

export const RATCHET_HELP = {
  "no-module-mock":
    "Do not mock modules (vi.mock, jest.mock, mock.module): take the dependency as a parameter or prop and pass a plain fake in the test. See docs/RUST-RULES.md#launcher-javascript.",
  "colocated-test":
    "Add <module>.test.js next to every logic module (node --test runs it in scripts/check.sh). See docs/RUST-RULES.md#launcher-javascript.",
  "component-filename":
    "Name a component file after the component it exports (Library.jsx exports Library, default or named). See docs/RUST-RULES.md#launcher-javascript.",
  "raw-color":
    "Use a color token (var(--acc), var(--panel), ...) from :root in apps/launcher/src/styles.css; define a new color there, not inline. See DESIGN.md section 11 and docs/RUST-RULES.md#launcher-javascript.",
  "raw-size":
    "Use a size token (var(--t-m) for text, var(--r-card) or var(--r-ctl) for radius) from apps/launcher/src/styles.css, not a raw px/rem value. See DESIGN.md section 11 and docs/RUST-RULES.md#launcher-javascript.",
};

const COLOR_RE = /(?<![\w&])#(?:[0-9a-fA-F]{8}|[0-9a-fA-F]{6}|[0-9a-fA-F]{3,4})\b|\b(?:rgba?|hsla?|oklch|oklab|lab|lch)\(/g;
const SIZE_RE = /(?<![\w.#-])\d*\.?\d+(?:px|rem|em)\b/g;
const SIZE_DECL_RE = /(?<![\w-])(?:font-size|border(?:-(?:top|bottom)-(?:left|right))?-radius)\s*:\s*([^;}]*)/g;
// Logic modules whose tests would only restate data.
const COLOCATION_EXEMPT = new Set(["fixtures.js"]);

const isTestPath = (p) => /\.test\.jsx?$/.test(p);
const baseName = (p) => p.slice(p.lastIndexOf("/") + 1);
const blankKeepingNewlines = (text) => text.replace(/[^\n]/g, " ");

function exportedNames(tokens) {
  const names = new Set();
  const punct = (t, v) => t && t.type === "punct" && t.value === v;
  for (let i = 0; i < tokens.length; i++) {
    const t = tokens[i];
    if (!(t.type === "ident" && t.value === "export")) continue;
    let j = i + 1;
    if (tokens[j]?.type === "ident" && tokens[j].value === "default") {
      j++;
      if (tokens[j]?.type === "ident" && ["async", "function", "class"].includes(tokens[j].value)) {
        j++;
        if (tokens[j]?.type === "ident" && tokens[j].value === "function") j++;
        if (punct(tokens[j], "*")) j++;
      }
      if (tokens[j]?.type === "ident") names.add(tokens[j].value);
      continue;
    }
    if (punct(tokens[j], "{")) {
      j++;
      let last = null;
      while (j < tokens.length && !punct(tokens[j], "}")) {
        if (tokens[j].type === "ident") {
          if (tokens[j].value === "as") {
            j++;
            if (tokens[j]?.type === "ident") names.add(tokens[j].value);
            last = null;
          } else {
            if (last) names.add(last);
            last = tokens[j].value;
          }
        } else if (punct(tokens[j], ",") && last) {
          names.add(last);
          last = null;
        }
        j++;
      }
      if (last) names.add(last);
      continue;
    }
    while (tokens[j]?.type === "ident" && ["async", "function", "const", "let", "class"].includes(tokens[j].value)) j++;
    if (tokens[j]?.type === "ident") names.add(tokens[j].value);
  }
  return names;
}

function cssWithoutTokens(source) {
  // Comments and custom-property declarations (`--token: value;`, where tokens are defined) are blanked, lines kept.
  return source
    .replace(/\/\*[\s\S]*?\*\//g, blankKeepingNewlines)
    .replace(/--[\w-]+\s*:[^;]*;/g, blankKeepingNewlines);
}

function lineOf(text, index) {
  let line = 1;
  for (let k = text.indexOf("\n"); k !== -1 && k < index; k = text.indexOf("\n", k + 1)) line++;
  return line;
}

/** files: [{ path, source }] with `/` separators. Returns findings for the ratcheted rules. */
export function lintStructure(files) {
  const findings = [];
  const paths = new Set(files.map((f) => f.path));
  const add = (file, line, rule, message) => findings.push({ file, line, col: 1, rule, message });

  for (const { path: file, source } of files) {
    const name = baseName(file);
    const test = isTestPath(file);

    if (file.endsWith(".css")) {
      const css = cssWithoutTokens(source);
      for (const m of css.matchAll(COLOR_RE)) {
        add(file, lineOf(css, m.index), "raw-color", `raw color \`${m[0]}\` outside a custom-property token`);
      }
      for (const decl of css.matchAll(SIZE_DECL_RE)) {
        for (const m of decl[1].matchAll(SIZE_RE)) {
          add(file, lineOf(css, decl.index), "raw-size", `raw size \`${m[0]}\` in \`${decl[0].split(":")[0].trim()}\``);
        }
      }
      continue;
    }

    const { tokens, strings } = tokenize(source);

    if (test) {
      for (let i = 0; i + 2 < tokens.length; i++) {
        const [a, dot, b] = [tokens[i], tokens[i + 1], tokens[i + 2]];
        if (a.type !== "ident" || dot.value !== "." || b.type !== "ident") continue;
        const mocks =
          ((a.value === "vi" || a.value === "jest") && (b.value === "mock" || b.value === "doMock")) ||
          (a.value === "mock" && b.value === "module");
        if (mocks) add(file, a.line, "no-module-mock", `\`${a.value}.${b.value}\` mocks a module`);
      }
      continue;
    }

    if (file.endsWith(".js") && !COLOCATION_EXEMPT.has(name) && !paths.has(file.replace(/\.js$/, ".test.js"))) {
      add(file, 1, "colocated-test", `no ${name.replace(/\.js$/, ".test.js")} next to this logic module`);
    }

    if (file.endsWith(".jsx") && /^[A-Z]/.test(name)) {
      const stem = name.replace(/\.jsx$/, "");
      const exported = exportedNames(tokens);
      if (!exported.has(stem)) {
        const seen = [...exported].join(", ") || "nothing";
        add(file, 1, "component-filename", `${name} does not export \`${stem}\` (exports: ${seen})`);
      }
    }

    if (name !== "fixtures.js") {
      for (const s of strings) {
        for (const m of s.text.matchAll(COLOR_RE)) {
          add(file, s.line + lineOf(s.text, m.index) - 1, "raw-color", `raw color \`${m[0]}\` in a string`);
        }
        for (const m of s.text.matchAll(SIZE_RE)) {
          add(file, s.line + lineOf(s.text, m.index) - 1, "raw-size", `raw size \`${m[0]}\` in a string`);
        }
      }
    }
  }
  return findings;
}

export function loadBaseline(file = BASELINE_PATH) {
  try {
    const raw = JSON.parse(fs.readFileSync(file, "utf8"));
    return Object.fromEntries(Object.entries(raw).filter(([k]) => !k.startsWith("_")));
  } catch (err) {
    if (err && err.code === "ENOENT") return {};
    throw err;
  }
}

export function saveBaseline(data, file = BASELINE_PATH) {
  const sorted = (o) => Object.fromEntries(Object.entries(o).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0)));
  const out = {
    _doc: "Ratchet baselines for the agent lint rules (#327). Counts only go down; see docs/RUST-RULES.md#lint-ratchet.",
  };
  for (const rule of Object.keys(data).sort()) out[rule] = sorted(data[rule]);
  fs.writeFileSync(file, `${JSON.stringify(out, null, 2)}\n`, "utf8");
}

function countByFile(findings, rule) {
  const counts = {};
  for (const f of findings) if (f.rule === rule) counts[f.file] = (counts[f.file] ?? 0) + 1;
  return counts;
}

/** Returns { errors, stale } for the ratcheted rules against a baseline ({ rule: { file: count } }). */
export function ratchet(findings, baseline, rules = RATCHET_RULES) {
  const errors = [];
  const stale = [];
  for (const rule of rules) {
    const allowed = baseline[rule] ?? {};
    const current = countByFile(findings, rule);
    for (const [file, count] of Object.entries(current).sort()) {
      const base = allowed[file] ?? 0;
      if (count > base) {
        const note = base ? ` (baseline ${base}, now ${count})` : "";
        for (const f of findings.filter((x) => x.rule === rule && x.file === file)) errors.push({ ...f, note });
      }
    }
    for (const [file, base] of Object.entries(allowed).sort()) {
      const count = current[file] ?? 0;
      if (count < base) stale.push(`${file}: ${rule}: baseline ${base}, now ${count}; lower it with --update-baseline`);
    }
  }
  return { errors, stale };
}

/** Baseline with every ratcheted rule set to today's counts (never raises one). */
export function updatedBaseline(findings, baseline, rules = RATCHET_RULES) {
  const next = { ...baseline };
  for (const rule of rules) {
    const current = countByFile(findings, rule);
    const old = baseline[rule];
    next[rule] = old
      ? Object.fromEntries(Object.entries(current).map(([f, c]) => [f, Math.min(c, old[f] ?? c)]))
      : current;
  }
  return next;
}

const LINT_EXTENSIONS = [".js", ".jsx", ".css"];

function collectFiles(dirPath, out = []) {
  for (const entry of fs.readdirSync(dirPath, { withFileTypes: true })) {
    const full = path.join(dirPath, entry.name);
    if (entry.isDirectory()) {
      collectFiles(full, out);
    } else if (entry.isFile() && LINT_EXTENSIONS.some((ext) => entry.name.endsWith(ext))) {
      out.push(full);
    }
  }
  return out;
}

export function lintDirectory(dirPath, repoRoot = path.resolve(HERE, "..")) {
  const files = collectFiles(dirPath).sort();
  const findings = [];
  const loaded = [];
  for (const file of files) {
    const source = fs.readFileSync(file, "utf8");
    const rel = path.relative(repoRoot, file).replaceAll("\\", "/");
    loaded.push({ path: rel, source });
    if (!file.endsWith(".css")) findings.push(...lintSource(source, file));
  }
  const structure = lintStructure(loaded); // repo-relative paths, the baseline keys
  return { filesScanned: files.length, findings, structure };
}

const isMain = process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isMain) {
  const args = process.argv.slice(2);
  const update = args.includes("--update-baseline");
  const dirArg = args.find((a) => !a.startsWith("--"));
  const repoRoot = path.resolve(HERE, "..");
  const targetDir = dirArg ? path.resolve(dirArg) : path.resolve(repoRoot, "apps/launcher/src");
  const rel = (file) => path.relative(repoRoot, file).replaceAll("\\", "/");
  const { filesScanned, findings, structure } = lintDirectory(targetDir, repoRoot);

  const relStructure = structure;
  let baseline = loadBaseline();
  if (update) {
    baseline = updatedBaseline(relStructure, baseline);
    saveBaseline(baseline);
  }
  const { errors, stale } = ratchet(relStructure, baseline);

  for (const f of findings) {
    console.error(`${rel(f.file)}:${f.line}:${f.col} [${f.rule}] ${f.message}`);
  }
  for (const f of errors) {
    console.error(`${f.file}:${f.line}:${f.col} [${f.rule}] ${f.message}${f.note}`);
  }
  for (const line of stale) console.error(line);
  const failed = findings.length + errors.length + stale.length;
  if (failed > 0) {
    const hinted = new Set(errors.map((f) => f.rule));
    for (const rule of RATCHET_RULES) if (hinted.has(rule)) console.error(`launcher-lint: [${rule}] ${RATCHET_HELP[rule]}`);
    console.error(`Launcher lint failed: ${failed} finding(s) across ${filesScanned} files.`);
    process.exit(1);
  }
  const summary = RATCHET_RULES.map((rule) => {
    const now = relStructure.filter((f) => f.rule === rule).length;
    const base = Object.values(baseline[rule] ?? {}).reduce((a, b) => a + b, 0);
    return `${rule} ${now}/${base}`;
  }).join(", ");
  console.log(`Launcher lint clean: 0 findings across ${filesScanned} files (ratchet now/baseline: ${summary}).`);
}
