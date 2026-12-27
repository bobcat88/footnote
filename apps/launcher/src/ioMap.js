// Pure data helpers for the on-demand Inputs and Outputs split view (CodeMap.jsx, #16).
// Kept pure so every filter, scope, citation-to-node lookup, and keyboard rule is unit-tested without a browser.

export const IO_CATEGORIES = [
  { id: "files", label: "Files", short: "Files" },
  { id: "config", label: "Config", short: "Config" },
  { id: "env_vars", label: "Env vars", short: "Env" },
  { id: "tables", label: "Tables", short: "Tables" },
  { id: "routes", label: "Routes", short: "Routes" },
];

export const IO_CATEGORY_IDS = ["all", ...IO_CATEGORIES.map((c) => c.id)];

export const IO_DIRECTIONS = [
  { id: "all", label: "All" },
  { id: "input", label: "Inputs" },
  { id: "output", label: "Outputs" },
];

const JAVA_SOURCE_ROOTS = [
  ["src", "main", "java"],
  ["src", "main", "kotlin"],
  ["src", "test", "java"],
  ["src", "test", "kotlin"],
  ["src", "java"],
];
const SINGLE_SOURCE_ROOTS = new Set(["src", "lib", "pkg", "app"]);

function startsWithSegs(dirs, at, prefix) {
  if (at + prefix.length > dirs.length) return false;
  for (let i = 0; i < prefix.length; i += 1) {
    if (dirs[at + i] !== prefix[i]) return false;
  }
  return true;
}

/** Match `crates/code`'s `module_block(path, depth)`: peel sub-module source roots so
 *  `libs/alpha/src/index.ts` -> `libs/alpha` and `billing/src/main/java/...` -> `billing`,
 *  while root-level `src/routes/orders.rs` stays `src/routes` and repo-root files are `.`. */
export function blockOfPath(path, depth = 2) {
  const parts = String(path ?? "").replace(/\\/g, "/").split("/").filter(Boolean);
  const dirs = parts.slice(0, -1);
  if (!dirs.length) return ".";
  for (let i = 1; i < dirs.length; i += 1) {
    if (JAVA_SOURCE_ROOTS.some((prefix) => startsWithSegs(dirs, i, prefix))) {
      return dirs.slice(0, i).join("/");
    }
    if (SINGLE_SOURCE_ROOTS.has(dirs[i]) && (dirs[i] === "src" || dirs[0] !== "src")) {
      return dirs.slice(0, i).join("/");
    }
  }
  return dirs.slice(0, Math.max(1, depth)).join("/");
}

/** Whether a repo-relative evidence path belongs to the selected map node (`scopeId`). */
export function matchesScope(evidencePath, scopeId, engine = true) {
  if (!scopeId) return true;
  const norm = String(evidencePath ?? "").replace(/\\/g, "/");
  if (!engine) return norm === scopeId;
  if (scopeId === ".") return !norm.includes("/");
  return norm === scopeId || norm.startsWith(`${scopeId}/`) || blockOfPath(norm, 2) === scopeId;
}

/** Whether an entry's direction (`input`, `output`, `both`) satisfies the selected direction filter. */
export function matchesDirection(itemDirection, filterDirection) {
  if (!filterDirection || filterDirection === "all") return true;
  if (itemDirection === "both") return true;
  return itemDirection === filterDirection;
}

/** Resolve which node id on the current Architecture Map level owns an evidence path. */
export function nodeIdForEvidence(evidencePath, nodes, engine = true) {
  if (!evidencePath || !Array.isArray(nodes) || !nodes.length) return null;
  const norm = String(evidencePath).replace(/\\/g, "/");
  const exact = nodes.find((n) => n.id === norm || n.path === norm);
  if (exact) return exact.id;
  if (engine) {
    const blk = blockOfPath(norm, 2);
    const byBlock = nodes.find((n) => n.id === blk || n.path === blk);
    if (byBlock) return byBlock.id;
    const prefix = nodes.find((n) => n.kind === "block" && (norm === n.id || norm.startsWith(`${n.id}/`)));
    if (prefix) return prefix.id;
  }
  return null;
}

/** Filter and shape the engine's `io_map` JSON for the split view across category, direction, search, and map scope. */
export function filterIoMap(data, { category = "all", direction = "all", query = "", scopeId = null, engine = true } = {}) {
  const q = String(query ?? "").trim().toLowerCase();
  const counts = { files: 0, config: 0, env_vars: 0, tables: 0, routes: 0, total: 0 };
  const unscopedCounts = { files: 0, config: 0, env_vars: 0, tables: 0, routes: 0, total: 0 };
  const sections = [];

  for (const cat of IO_CATEGORIES) {
    const rawItems = Array.isArray(data?.[cat.id]) ? data[cat.id] : [];
    unscopedCounts[cat.id] = rawItems.length;
    unscopedCounts.total += rawItems.length;

    const matched = [];
    for (const item of rawItems) {
      const allEvidence = Array.isArray(item.evidence) ? item.evidence : [];
      const scopedEvidence = scopeId
        ? allEvidence.filter((ev) => matchesScope(ev.path, scopeId, engine))
        : allEvidence;
      if (scopeId && scopedEvidence.length === 0) continue;

      const effectiveDir = scopeId ? mergeDirections(scopedEvidence, item.direction) : (item.direction ?? "input");
      if (!matchesDirection(effectiveDir, direction)) continue;

      if (q) {
        const hay = [
          item.name,
          item.detail,
          ...scopedEvidence.map((ev) => ev.cite || `${ev.path}:${ev.line}`),
        ]
          .filter(Boolean)
          .join(" ")
          .toLowerCase();
        if (!hay.includes(q)) continue;
      }

      matched.push({
        ...item,
        category: cat.id,
        direction: effectiveDir,
        evidence: scopedEvidence,
      });
    }

    counts[cat.id] = matched.length;
    counts.total += matched.length;
    if (category === "all" || category === cat.id) {
      sections.push({ ...cat, items: matched });
    }
  }

  return {
    sections,
    counts,
    unscopedTotal: unscopedCounts.total,
    visibleTotal: sections.reduce((sum, s) => sum + s.items.length, 0),
  };
}

function mergeDirections(evidence, fallback) {
  let seenIn = false;
  let seenOut = false;
  for (const ev of evidence) {
    if (ev.direction === "input") seenIn = true;
    else if (ev.direction === "output") seenOut = true;
    else if (ev.direction === "both") {
      seenIn = true;
      seenOut = true;
    }
  }
  if (seenIn && seenOut) return "both";
  if (seenIn) return "input";
  if (seenOut) return "output";
  return fallback ?? "input";
}

/** Human-readable short badge label for an I/O direction. */
export function directionLabel(dir) {
  if (dir === "both") return "in / out";
  if (dir === "output") return "out";
  return "in";
}

/** Keyboard roving-tabindex navigation across the category filter tablist. */
export function nextCategoryId(current, key) {
  const idx = IO_CATEGORY_IDS.indexOf(current);
  const at = idx === -1 ? 0 : idx;
  if (key === "ArrowRight") return IO_CATEGORY_IDS[(at + 1) % IO_CATEGORY_IDS.length];
  if (key === "ArrowLeft") return IO_CATEGORY_IDS[(at + IO_CATEGORY_IDS.length - 1) % IO_CATEGORY_IDS.length];
  if (key === "Home") return IO_CATEGORY_IDS[0];
  if (key === "End") return IO_CATEGORY_IDS[IO_CATEGORY_IDS.length - 1];
  return null;
}
