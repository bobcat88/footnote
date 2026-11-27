// Pure logic for the global quick-search and memory quick-capture palette (#87).
// Kept free of DOM and Tauri imports so `node --test` verifies every rule directly.

export const PALETTE_SHORTCUT = ["Ctrl", "Shift", "Space"];
export const PALETTE_SHORTCUT_LABEL = PALETTE_SHORTCUT.join("+");
export const MAX_QUERY_LEN = 500;
export const MAX_MEMORY_TEXT_LEN = 2000;
export const MAX_TAGS = 10;

export const MEMORY_KINDS = [
  { id: "fact", label: "Fact", hint: "Architecture, constraint, or decision" },
  { id: "preference", label: "Preference", hint: "Workflow or style rule" },
  { id: "fix", label: "Fix", hint: "Bug cause and resolution" },
  { id: "session", label: "Note", hint: "Handoff or short working note" },
];

export const SEARCH_FILTERS = [
  { id: "all", label: "All" },
  { id: "memory", label: "Memory" },
  { id: "library", label: "Library" },
  { id: "code", label: "Code" },
];

export const QUICK_ACTIONS = [
  { id: "action:capture", kind: "action", action: "capture", title: "Capture a memory", detail: "Save a one-line fact, preference, or fix", shortcut: ">" },
  { id: "action:inbox", kind: "action", action: "route", route: "inbox", title: "Open Review Inbox", detail: "Approve pending memories, skill edits, docs, and index actions" },
  { id: "action:memory", kind: "action", action: "route", route: "memory", title: "Open Memory", detail: "Browse and review saved memories" },
  { id: "action:library", kind: "action", action: "route", route: "library", title: "Open Library", detail: "Manage indexed docs and corpora" },
  { id: "action:code", kind: "action", action: "route", route: "code", title: "Open Code", detail: "Inspect architecture maps and symbol callers" },
  { id: "action:search", kind: "action", action: "route", route: "search", title: "Open Full Search", detail: "Run multi-product search in the main window" },
  { id: "action:overview", kind: "action", action: "route", route: "overview", title: "Open Overview", detail: "Projects, agents, and weekly activity" },
];

/** Format a shortcut array or string consistently (`["Ctrl", "Shift", "Space"]` -> `"Ctrl+Shift+Space"`). */
export function formatShortcut(keys = PALETTE_SHORTCUT) {
  if (typeof keys === "string") {
    return keys
      .split("+")
      .map((k) => k.trim())
      .filter(Boolean)
      .join("+");
  }
  return Array.isArray(keys) ? keys.map((k) => String(k).trim()).filter(Boolean).join("+") : PALETTE_SHORTCUT_LABEL;
}

/** Detect whether the user typed a capture prefix in search mode (`> ...`, `/remember ...`, `+ ...`). */
export function detectCapturePrefix(raw) {
  const s = String(raw ?? "");
  const trimmedStart = s.trimStart();
  const patterns = [
    /^>\s*remember\s+(.*)$/is,
    /^>\s*remember$/is,
    /^>\s*(.*)$/s,
    /^\/remember\s+(.*)$/is,
    /^\/remember$/is,
    /^\+\s+(.*)$/s,
  ];
  for (const re of patterns) {
    const m = trimmedStart.match(re);
    if (m) {
      return { matched: true, rest: (m[1] ?? "").trimStart() };
    }
  }
  return { matched: false, rest: s };
}

/**
 * Parse a one-line memory capture input.
 * Supports optional inline tokens:
 *   - `@project-name` or `@global` overrides the selected scope
 *   - `#tag` adds up to MAX_TAGS lowercase tags
 *   - leading `fact:` / `preference:` / `pref:` / `fix:` / `session:` / `note:` overrides kind
 */
export function parseCaptureInput(raw, { defaultScope = "global", defaultKind = "fact", knownScopes = [] } = {}) {
  let body = String(raw ?? "").trim();
  let scope = defaultScope || "global";
  let kind = MEMORY_KINDS.some((k) => k.id === defaultKind) ? defaultKind : "fact";
  const tags = [];

  // Strip optional leading command word if someone pasted `> remember ...` directly into capture mode.
  body = body.replace(/^(?:>\s*)?(?:\/?remember)\b\s*:?\s*/i, "");

  // Optional leading kind prefix (`fix: ...`, `pref: ...`, `preference: ...`, `fact: ...`, `note: ...`, `session: ...`).
  const kindMatch = body.match(/^(fact|preference|pref|fix|session|note)\s*:\s*(.*)$/is);
  if (kindMatch) {
    const k = kindMatch[1].toLowerCase();
    kind = k === "pref" ? "preference" : k === "note" ? "session" : k;
    body = kindMatch[2].trim();
  }

  // Extract inline `#tags` and `@scope` tokens while keeping the prose clean.
  const knownLower = new Map(knownScopes.map((s) => [String(s).toLowerCase(), String(s)]));
  const words = body.split(/\s+/).filter(Boolean);
  const kept = [];
  for (const token of words) {
    if (token.startsWith("@") && token.length > 1) {
      const candidate = token.slice(1).replace(/[.,;:!?]+$/, "");
      if (/^[a-zA-Z0-9._-]+$/.test(candidate)) {
        const lower = candidate.toLowerCase();
        if (lower === "global" || lower === "user") {
          scope = "global";
          continue;
        }
        if (knownLower.has(lower)) {
          scope = knownLower.get(lower);
          continue;
        }
        // Only treat unknown `@word` as a project scope when it looks like a scope token (not an email).
        if (!token.includes(".") || knownLower.size === 0) {
          scope = candidate;
          continue;
        }
      }
    }
    if (token.startsWith("#") && token.length > 1) {
      const tag = token.slice(1).replace(/[.,;:!?]+$/, "").toLowerCase();
      if (/^[a-z0-9][a-z0-9._-]{0,39}$/.test(tag)) {
        if (!tags.includes(tag) && tags.length < MAX_TAGS) tags.push(tag);
        continue;
      }
    }
    kept.push(token);
  }

  const text = kept.join(" ").trim();
  if (!text) {
    return { text: "", scope, kind, tags, valid: false, error: "Write a short fact, preference, or fix to remember." };
  }
  if (text.length > MAX_MEMORY_TEXT_LEN) {
    return {
      text,
      scope,
      kind,
      tags,
      valid: false,
      error: `Memories must be at most ${MAX_MEMORY_TEXT_LEN} characters.`,
    };
  }
  return { text, scope, kind, tags, valid: true, error: null };
}

/** Map a product name to its full-window route. */
export function routeForProduct(product) {
  if (product === "memory") return "memory";
  if (product === "library") return "library";
  if (product === "code") return "code/symbol";
  return "search";
}

/** Format a search hit into a clean clipboard string. */
export function formatResultCopy(item) {
  if (!item) return "";
  if (item.product === "memory") {
    return item.title || "";
  }
  if (item.product === "code") {
    return [item.detail, item.snippet].filter(Boolean).join("\n");
  }
  return [item.title, item.detail, item.snippet].filter(Boolean).join("\n");
}

/**
 * Flatten `footnote find` output into keyboard-navigable listbox items and per-product status summaries.
 */
export function flattenFindResults(findData, filter = "all") {
  const products = Array.isArray(findData?.products) ? findData.products : [];
  const counts = { all: 0, memory: 0, library: 0, code: 0 };
  const items = [];
  const sections = [];

  for (const p of products) {
    const list = Array.isArray(p.results) ? p.results : [];
    if (p.product in counts) counts[p.product] = list.length;
    counts.all += list.length;

    if (filter !== "all" && p.product !== filter) continue;

    const sectionItems = list.map((r, idx) => {
      const domId = `pal-opt-${p.product}-${r.id ?? idx}`;
      return {
        id: `${p.product}:${r.id ?? r.detail ?? idx}`,
        domId,
        kind: "result",
        product: p.product,
        memoryId: p.product === "memory" ? r.id : null,
        title: String(r.title ?? ""),
        detail: String(r.detail ?? ""),
        snippet: r.snippet && r.snippet !== r.title ? String(r.snippet) : "",
        source: r.source ? String(r.source) : "",
        route: routeForProduct(p.product),
      };
    });

    sections.push({
      product: p.product,
      state: p.state ?? (sectionItems.length ? "ok" : "nothing_found"),
      error: p.error ?? null,
      items: sectionItems,
    });
    items.push(...sectionItems);
  }

  return { items, sections, counts };
}

/** Filter built-in starter quick actions when search input is empty or starts with `/`. */
export function filterQuickActions(query = "") {
  const q = String(query ?? "").trim().replace(/^\/+/, "").toLowerCase();
  const list = q
    ? QUICK_ACTIONS.filter((a) => `${a.title} ${a.detail}`.toLowerCase().includes(q))
    : QUICK_ACTIONS;
  return list.map((a) => ({ ...a, domId: `pal-opt-${a.id.replace(/[^a-z0-9_-]/gi, "-")}` }));
}

/** Clamp or wrap keyboard listbox selection index. */
export function moveSelection(current, delta, total) {
  if (total <= 0) return -1;
  if (current < 0 || current >= total) {
    return delta >= 0 ? 0 : total - 1;
  }
  return (current + delta + total) % total;
}

/** Parse palette URL parameters (for `?mock=1&mode=capture&q=pagination`). */
export function parsePaletteParams(search = "", hash = "") {
  const raw = search || (hash.includes("?") ? hash.slice(hash.indexOf("?")) : "");
  const params = new URLSearchParams(raw);
  const mode = params.get("mode") === "capture" ? "capture" : "search";
  const query = (params.get("q") ?? "").slice(0, MAX_QUERY_LEN);
  const filter = SEARCH_FILTERS.some((f) => f.id === params.get("filter")) ? params.get("filter") : "all";
  return { mode, query, filter };
}
