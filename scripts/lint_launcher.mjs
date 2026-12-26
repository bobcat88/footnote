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
 *   - raw-color / raw-size: colors, font sizes and radii written inline instead of as tokens.css tokens
 *
 * Suppression: `// lint-ignore: <rule> — <reason>` on the same line or line immediately above.
 * `--update-baseline` lowers the recorded counts to today's (it never raises one).
 */

import fs from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";
import { fileURLToPath } from "node:url";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const BASELINE_PATH = path.join(HERE, "lint-baseline.json");
const LAUNCHER_PKG_JSON = path.resolve(HERE, "../apps/launcher/package.json");

let cachedParseAst = undefined;
function getParseAst() {
  if (cachedParseAst !== undefined) return cachedParseAst;
  try {
    const req = createRequire(LAUNCHER_PKG_JSON);
    const mod = req("rolldown/parseAst");
    cachedParseAst = typeof mod?.parseAst === "function" ? mod.parseAst : null;
  } catch {
    // ignore: apps/launcher/node_modules may not be installed yet before npm ci
    cachedParseAst = null;
  }
  return cachedParseAst;
}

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
// Scope-aware no-undef check (#858), powered by rolldown/parseAst (already in devDependencies).
// ---------------------------------------------------------------------------------------------

const DEFAULT_GLOBALS = new Set([
  // ECMAScript built-ins
  "globalThis", "undefined", "NaN", "Infinity",
  "__MOCK__", // replaced at build time (apps/launcher/vite.config.js)
  "Object", "Function", "Boolean", "Symbol", "Error", "AggregateError", "EvalError",
  "RangeError", "ReferenceError", "SyntaxError", "TypeError", "URIError",
  "Number", "BigInt", "Math", "Date", "String", "RegExp", "Array",
  "Int8Array", "Uint8Array", "Uint8ClampedArray", "Int16Array", "Uint16Array",
  "Int32Array", "Uint32Array", "Float32Array", "Float64Array", "BigInt64Array", "BigUint64Array",
  "Map", "Set", "WeakMap", "WeakSet", "ArrayBuffer", "SharedArrayBuffer", "DataView",
  "JSON", "Promise", "Proxy", "Reflect", "Intl", "WeakRef", "FinalizationRegistry",
  "eval", "isFinite", "isNaN", "parseFloat", "parseInt",
  "decodeURI", "decodeURIComponent", "encodeURI", "encodeURIComponent", "structuredClone",
  "queueMicrotask", "atob", "btoa", "console",
  // Browser / DOM / WebView globals
  "window", "self", "document", "location", "history", "navigator", "screen",
  "localStorage", "sessionStorage", "performance", "crypto", "CSS",
  "fetch", "Headers", "Request", "Response", "AbortController", "AbortSignal",
  "URL", "URLSearchParams", "FormData", "Blob", "File", "FileReader",
  "TextEncoder", "TextDecoder", "ReadableStream", "WritableStream", "TransformStream",
  "setTimeout", "clearTimeout", "setInterval", "clearInterval",
  "requestAnimationFrame", "cancelAnimationFrame", "requestIdleCallback", "cancelIdleCallback",
  "addEventListener", "removeEventListener", "dispatchEvent", "matchMedia", "getComputedStyle",
  "getSelection", "scrollTo", "scrollBy", "open", "close", "focus", "blur",
  "alert", "confirm", "prompt", "innerWidth", "innerHeight", "devicePixelRatio",
  "Event", "CustomEvent", "MouseEvent", "PointerEvent", "KeyboardEvent", "FocusEvent", "InputEvent",
  "EventTarget", "Node", "Element", "HTMLElement", "HTMLInputElement", "HTMLTextAreaElement",
  "HTMLSelectElement", "HTMLButtonElement", "SVGElement", "Document", "DocumentFragment",
  "ShadowRoot", "Range", "DOMRect", "DOMParser", "XMLSerializer",
  "ResizeObserver", "IntersectionObserver", "MutationObserver",
  "ClipboardItem", "Notification", "WebSocket", "EventSource", "Worker",
]);

const TEST_EXTRA_GLOBALS = new Set([
  "process", "Buffer", "global",
]);

function offsetToLineCol(source, offset) {
  let line = 1;
  let lastNl = -1;
  for (let i = source.indexOf("\n"); i !== -1 && i < offset; i = source.indexOf("\n", i + 1)) {
    line++;
    lastNl = i;
  }
  return { line, col: offset - lastNl };
}

/** Whether `rolldown/parseAst` is loadable for the scope-aware `no-undef` check. */
export function hasNoUndefParser() {
  return getParseAst() !== null;
}

/**
 * Scope-aware `no-undef` check across a single JS/JSX module using rolldown's oxc AST parser.
 * Returns [] when `rolldown/parseAst` is unavailable (caller can check `hasNoUndefParser()`).
 */
export function lintNoUndef(source, filePath = "<input>", { parseAst = getParseAst() } = {}) {
  if (!parseAst) return [];
  const isJsx = filePath.endsWith(".jsx") || filePath.endsWith(".tsx");
  const isTest = isTestPath(filePath);
  let ast;
  try {
    ast = parseAst(source, { sourceType: "module", lang: isJsx ? "jsx" : "js" });
  } catch (err) {
    const pos = typeof err?.pos === "number" ? offsetToLineCol(source, err.pos) : { line: 1, col: 1 };
    return [{ file: filePath, line: pos.line, col: pos.col, rule: "no-undef", message: `Parse error: ${err?.message ?? err}` }];
  }

  const { comments } = tokenize(source);
  const suppressions = buildSuppressionMap(comments);
  const refs = [];
  const rootScope = { kind: "module", parent: null, bindings: new Set() };

  const childScope = (kind, parent) => ({ kind, parent, bindings: new Set() });
  const nearestVarScope = (scope) => {
    let cur = scope;
    while (cur && cur.kind !== "module" && cur.kind !== "function") cur = cur.parent;
    return cur ?? rootScope;
  };
  const declare = (scope, name, kind = "lex") => {
    if (!name) return;
    if (kind === "var") nearestVarScope(scope).bindings.add(name);
    else scope.bindings.add(name);
  };
  const addRef = (scope, node) => {
    if (node && typeof node.name === "string") refs.push({ name: node.name, start: node.start ?? 0, scope });
  };
  const isDeclared = (scope, name) => {
    for (let cur = scope; cur; cur = cur.parent) {
      if (cur.bindings.has(name)) return true;
    }
    return false;
  };

  function visitPattern(node, scope, kind = "lex") {
    if (!node) return;
    switch (node.type) {
      case "Identifier":
        declare(scope, node.name, kind);
        break;
      case "ObjectPattern":
        for (const prop of node.properties ?? []) {
          if (prop.type === "RestElement") {
            visitPattern(prop.argument, scope, kind);
          } else {
            if (prop.computed) visit(prop.key, scope);
            visitPattern(prop.value, scope, kind);
          }
        }
        break;
      case "ArrayPattern":
        for (const el of node.elements ?? []) visitPattern(el, scope, kind);
        break;
      case "AssignmentPattern":
        visitPattern(node.left, scope, kind);
        visit(node.right, scope);
        break;
      case "RestElement":
        visitPattern(node.argument, scope, kind);
        break;
      case "MemberExpression":
        // For `for (obj.prop of list)` or `[obj.prop] = list`, the target is an expression, not a binding.
        visit(node, scope);
        break;
      default:
        break;
    }
  }

  function visitJsxTagName(node, scope) {
    if (!node) return;
    if (node.type === "JSXIdentifier") {
      // Lowercase single tag names (`div`, `svg`, `custom-el`) are intrinsic DOM elements.
      if (!/^[a-z]/.test(node.name)) addRef(scope, node);
    } else if (node.type === "JSXMemberExpression") {
      let base = node.object;
      while (base && base.type === "JSXMemberExpression") base = base.object;
      if (base && base.type === "JSXIdentifier") addRef(scope, base);
    }
  }

  function visit(node, scope) {
    if (!node || typeof node !== "object") return;
    switch (node.type) {
      case "Program":
        for (const stmt of node.body ?? []) visit(stmt, scope);
        break;
      case "ImportDeclaration":
        for (const spec of node.specifiers ?? []) {
          declare(rootScope, spec.local?.name, "lex");
        }
        break;
      case "ExportNamedDeclaration":
        if (node.declaration) {
          visit(node.declaration, scope);
        } else if (!node.source) {
          for (const spec of node.specifiers ?? []) {
            if (spec.local?.type === "Identifier") addRef(scope, spec.local);
          }
        }
        break;
      case "ExportDefaultDeclaration":
        visit(node.declaration, scope);
        break;
      case "ExportAllDeclaration":
        break;
      case "FunctionDeclaration": {
        if (node.id?.name) declare(scope, node.id.name, "var");
        const fnScope = childScope("function", scope);
        fnScope.bindings.add("arguments");
        for (const param of node.params ?? []) visitPattern(param, fnScope, "lex");
        visit(node.body, fnScope);
        break;
      }
      case "FunctionExpression": {
        const fnScope = childScope("function", scope);
        fnScope.bindings.add("arguments");
        if (node.id?.name) declare(fnScope, node.id.name, "lex");
        for (const param of node.params ?? []) visitPattern(param, fnScope, "lex");
        visit(node.body, fnScope);
        break;
      }
      case "ArrowFunctionExpression": {
        const fnScope = childScope("function", scope);
        for (const param of node.params ?? []) visitPattern(param, fnScope, "lex");
        visit(node.body, fnScope);
        break;
      }
      case "ClassDeclaration": {
        if (node.id?.name) declare(scope, node.id.name, "lex");
        if (node.superClass) visit(node.superClass, scope);
        const clsScope = childScope("block", scope);
        visit(node.body, clsScope);
        break;
      }
      case "ClassExpression": {
        if (node.superClass) visit(node.superClass, scope);
        const clsScope = childScope("block", scope);
        if (node.id?.name) declare(clsScope, node.id.name, "lex");
        visit(node.body, clsScope);
        break;
      }
      case "ClassBody":
        for (const el of node.body ?? []) visit(el, scope);
        break;
      case "MethodDefinition":
      case "PropertyDefinition":
      case "AccessorProperty":
        if (node.computed) visit(node.key, scope);
        if (node.value) visit(node.value, scope);
        break;
      case "StaticBlock": {
        const sb = childScope("block", scope);
        for (const stmt of node.body ?? []) visit(stmt, sb);
        break;
      }
      case "BlockStatement": {
        const blk = childScope("block", scope);
        for (const stmt of node.body ?? []) visit(stmt, blk);
        break;
      }
      case "VariableDeclaration": {
        const kind = node.kind === "var" ? "var" : "lex";
        for (const d of node.declarations ?? []) {
          visitPattern(d.id, scope, kind);
          if (d.init) visit(d.init, scope);
        }
        break;
      }
      case "ForStatement": {
        const loopScope = childScope("block", scope);
        if (node.init) visit(node.init, loopScope);
        if (node.test) visit(node.test, loopScope);
        if (node.update) visit(node.update, loopScope);
        visit(node.body, loopScope);
        break;
      }
      case "ForInStatement":
      case "ForOfStatement": {
        const loopScope = childScope("block", scope);
        if (node.left?.type === "VariableDeclaration") {
          visit(node.left, loopScope);
        } else {
          visitPattern(node.left, loopScope, "lex");
          if (node.left?.type === "Identifier") addRef(loopScope, node.left);
        }
        visit(node.right, loopScope);
        visit(node.body, loopScope);
        break;
      }
      case "CatchClause": {
        const catchScope = childScope("block", scope);
        if (node.param) visitPattern(node.param, catchScope, "lex");
        visit(node.body, catchScope);
        break;
      }
      case "SwitchStatement": {
        visit(node.discriminant, scope);
        const swScope = childScope("block", scope);
        for (const c of node.cases ?? []) {
          if (c.test) visit(c.test, swScope);
          for (const stmt of c.consequent ?? []) visit(stmt, swScope);
        }
        break;
      }
      case "TryStatement":
        visit(node.block, scope);
        if (node.handler) visit(node.handler, scope);
        if (node.finalizer) visit(node.finalizer, scope);
        break;
      case "IfStatement":
      case "ConditionalExpression":
        visit(node.test, scope);
        visit(node.consequent, scope);
        if (node.alternate) visit(node.alternate, scope);
        break;
      case "WhileStatement":
      case "DoWhileStatement":
        visit(node.test, scope);
        visit(node.body, scope);
        break;
      case "LabeledStatement":
        visit(node.body, scope);
        break;
      case "ReturnStatement":
      case "ThrowStatement":
      case "YieldExpression":
      case "AwaitExpression":
      case "UnaryExpression":
      case "UpdateExpression":
      case "SpreadElement":
        if (node.argument) visit(node.argument, scope);
        break;
      case "ExpressionStatement":
      case "ChainExpression":
      case "ParenthesizedExpression":
      case "JSXExpressionContainer":
      case "JSXSpreadChild":
        visit(node.expression, scope);
        break;
      case "BinaryExpression":
      case "LogicalExpression":
      case "AssignmentExpression":
        if (node.type === "AssignmentExpression" && (node.left?.type === "ObjectPattern" || node.left?.type === "ArrayPattern")) {
          // Destructuring assignment writes to existing bindings; collect identifier targets as refs.
          visitAssignTarget(node.left, scope);
        } else {
          visit(node.left, scope);
        }
        visit(node.right, scope);
        break;
      case "SequenceExpression":
      case "TemplateLiteral":
        for (const expr of node.expressions ?? []) visit(expr, scope);
        break;
      case "TaggedTemplateExpression":
        visit(node.tag, scope);
        visit(node.quasi, scope);
        break;
      case "CallExpression":
      case "NewExpression":
        visit(node.callee, scope);
        for (const arg of node.arguments ?? []) visit(arg, scope);
        break;
      case "ImportExpression":
        visit(node.source, scope);
        if (node.options) visit(node.options, scope);
        break;
      case "MemberExpression":
        visit(node.object, scope);
        if (node.computed) visit(node.property, scope);
        break;
      case "ArrayExpression":
        for (const el of node.elements ?? []) visit(el, scope);
        break;
      case "ObjectExpression":
        for (const prop of node.properties ?? []) {
          if (prop.type === "SpreadElement") {
            visit(prop.argument, scope);
          } else {
            if (prop.computed) visit(prop.key, scope);
            visit(prop.value, scope);
          }
        }
        break;
      case "JSXElement":
        visit(node.openingElement, scope);
        for (const ch of node.children ?? []) visit(ch, scope);
        break;
      case "JSXFragment":
        for (const ch of node.children ?? []) visit(ch, scope);
        break;
      case "JSXOpeningElement":
        visitJsxTagName(node.name, scope);
        for (const attr of node.attributes ?? []) {
          if (attr.type === "JSXSpreadAttribute") visit(attr.argument, scope);
          else if (attr.value) visit(attr.value, scope);
        }
        break;
      case "Identifier":
        addRef(scope, node);
        break;
      case "BreakStatement":
      case "ContinueStatement":
      case "EmptyStatement":
      case "DebuggerStatement":
      case "Literal":
      case "ThisExpression":
      case "Super":
      case "MetaProperty":
      case "JSXClosingElement":
      case "JSXEmptyExpression":
      case "JSXText":
      case "PrivateIdentifier":
        break;
      default:
        break;
    }
  }

  function visitAssignTarget(node, scope) {
    if (!node) return;
    if (node.type === "Identifier") {
      addRef(scope, node);
    } else if (node.type === "MemberExpression") {
      visit(node, scope);
    } else if (node.type === "ObjectPattern") {
      for (const prop of node.properties ?? []) {
        if (prop.type === "RestElement") visitAssignTarget(prop.argument, scope);
        else {
          if (prop.computed) visit(prop.key, scope);
          visitAssignTarget(prop.value, scope);
        }
      }
    } else if (node.type === "ArrayPattern") {
      for (const el of node.elements ?? []) visitAssignTarget(el, scope);
    } else if (node.type === "AssignmentPattern") {
      visitAssignTarget(node.left, scope);
      visit(node.right, scope);
    }
  }

  visit(ast, rootScope);

  const findings = [];
  for (const ref of refs) {
    if (isDeclared(ref.scope, ref.name)) continue;
    if (DEFAULT_GLOBALS.has(ref.name)) continue;
    if (isTest && TEST_EXTRA_GLOBALS.has(ref.name)) continue;
    const { line, col } = offsetToLineCol(source, ref.start);
    const suppressed = suppressions.get(line);
    if (suppressed && suppressed.has("no-undef")) continue;
    findings.push({ file: filePath, line, col, rule: "no-undef", message: `'${ref.name}' is not defined` });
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
    "Use a color token (var(--acc), var(--panel), ...) from :root in apps/launcher/src/tokens.css; define a new color there, not inline. See DESIGN.md section 11 and docs/RUST-RULES.md#launcher-javascript.",
  "raw-size":
    "Use a size token (var(--t-m) for text, var(--r-card) or var(--r-ctl) for radius) from apps/launcher/src/tokens.css, not a raw px/rem value. See DESIGN.md section 11 and docs/RUST-RULES.md#launcher-javascript.",
};

const COLOR_RE = /(?<![\w&])#(?:[0-9a-fA-F]{8}|[0-9a-fA-F]{6}|[0-9a-fA-F]{3,4})\b|\b(?:rgba?|hsla?|oklch|oklab|lab|lch)\(/g;
const SIZE_RE = /(?<![\w.#-])\d*\.?\d+(?:px|rem|em)\b/g;
const SIZE_DECL_RE = /(?<![\w-])(?:font(?:-size)?|border(?:-(?:top|bottom)-(?:left|right))?-radius)\s*:\s*([^;}]*)/g;
// CSS named colors, matched only inside declaration values (never selectors, strings or var() names).
const CSS_DECL_RE = /(?<=[{;]\s*)([\w-]+)\s*:([^;{}]*)(?=[;}])/g;
const NAMED_COLOR_RE =
  /(?<![\w.#-])(?:white|black|red|green|blue|yellow|orange|purple|pink|gr[ae]y|silver|maroon|olive|lime|aqua|teal|navy|fuchsia|cyan|magenta|gold|brown|violet|indigo|crimson|coral|salmon|whitesmoke|gainsboro|(?:dark|light|dim)(?:gr[ae]y|red|green|blue))(?![\w(-])/gi;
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
    .replace(/(?<=(?:^|[{;])\s*)--[\w-]+\s*:[^;{}]*;?/g, blankKeepingNewlines);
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
      for (const decl of css.matchAll(CSS_DECL_RE)) {
        const [, prop, value] = decl;
        if (prop === "font" || prop === "font-family") continue; // family names such as `Arial Black`
        const bare = value.replace(/"[^"]*"|'[^']*'|url\([^)]*\)/g, blankKeepingNewlines);
        const start = decl.index + decl[0].length - value.length;
        for (const m of bare.matchAll(NAMED_COLOR_RE)) {
          add(file, lineOf(css, start + m.index), "raw-color", `named color \`${m[0]}\` outside a custom-property token`);
        }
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
    if (!file.endsWith(".css")) {
      findings.push(...lintSource(source, file));
      findings.push(...lintNoUndef(source, file));
    }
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
