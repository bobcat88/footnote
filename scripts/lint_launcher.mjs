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
 * Suppression: `// lint-ignore: <rule> — <reason>` on the same line or line immediately above.
 */

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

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
      while (i < len && source[i] !== quote) {
        if (source[i] === "\\") {
          advance();
          if (i < len) advance();
        } else {
          advance();
        }
      }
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
    while (i < len) {
      const c = source[i];
      if (c === "\\") {
        advance();
        if (i < len) advance();
      } else if (c === "`") {
        advance();
        tokens.push({ type: "string", value: "`", line: chunkLine, col: chunkCol });
        return;
      } else if (c === "$" && source[i + 1] === "{") {
        advance();
        advance();
        templateBraceStack.push(0);
        return;
      } else {
        advance();
      }
    }
  }

  return { tokens, comments };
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

function collectFiles(dirPath, out = []) {
  for (const entry of fs.readdirSync(dirPath, { withFileTypes: true })) {
    const full = path.join(dirPath, entry.name);
    if (entry.isDirectory()) {
      collectFiles(full, out);
    } else if (entry.isFile() && (entry.name.endsWith(".js") || entry.name.endsWith(".jsx"))) {
      out.push(full);
    }
  }
  return out;
}

export function lintDirectory(dirPath) {
  const files = collectFiles(dirPath).sort();
  const findings = [];
  for (const file of files) {
    const src = fs.readFileSync(file, "utf8");
    findings.push(...lintSource(src, file));
  }
  return { filesScanned: files.length, findings };
}

const isMain = process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isMain) {
  const targetDir = process.argv[2] ? path.resolve(process.argv[2]) : path.resolve("apps/launcher/src");
  const { filesScanned, findings } = lintDirectory(targetDir);
  if (findings.length > 0) {
    for (const f of findings) {
      const rel = path.relative(process.cwd(), f.file).replaceAll("\\", "/");
      console.error(`${rel}:${f.line}:${f.col} [${f.rule}] ${f.message}`);
    }
    console.error(`Launcher lint failed: ${findings.length} finding(s) across ${filesScanned} files.`);
    process.exit(1);
  }
  console.log(`Launcher lint clean: 0 findings across ${filesScanned} files.`);
}
