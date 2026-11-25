// Pure view helpers for the Skills screen (#59): revision provenance formatting, wide split-layout threshold,
// selection continuity, and in-flight Approve/Reject busy-state derivation. Tested directly under `node --test`.

/** Container inline width (px) where the Skills screen switches from a single reading column to the split review workbench. */
export const SPLIT_MIN_WIDTH = 1020;

const AGENT_LABELS = {
  claude: "Claude Code",
  "claude-code": "Claude Code",
  codex: "Codex",
  antigravity: "Antigravity",
  "deepseek-harness": "DeepSeek Harness",
  grok: "Grok",
  cursor: "Cursor",
  windsurf: "Windsurf",
};

const clean = (value) => {
  if (typeof value !== "string") return null;
  const trimmed = value.trim();
  if (!trimmed || trimmed.toLowerCase() === "unknown") return null;
  return trimmed;
};

/** Human-readable agent name from a raw agent/client identifier, or null when unknown. */
export function formatAgent(agent) {
  const raw = clean(agent);
  if (!raw) return null;
  return AGENT_LABELS[raw.toLowerCase()] ?? raw;
}

/** First 8 characters of a session id for compact display, or null when absent/unknown. */
export function shortSession(session) {
  const raw = clean(session);
  return raw ? raw.slice(0, 8) : null;
}

/** Build structured provenance for a pending skill change or revision, falling back gracefully for legacy revisions. */
export function formatProvenance(item) {
  const agent = formatAgent(item?.agent);
  const model = clean(item?.model);
  const session = clean(item?.session);
  const short = shortSession(session);
  const hasSpecific = Boolean(agent || model || session);
  const proposedBy = agent ?? "an agent";
  const details = [model, short ? `session ${short}` : null].filter(Boolean);
  const summary = hasSpecific
    ? `Proposed by ${proposedBy}${details.length ? ` (${details.join(", ")})` : ""}`
    : "Proposed by an agent";
  return {
    agent,
    model,
    session,
    shortSession: short,
    hasSpecific,
    proposedBy,
    summary,
  };
}

/** Stable list key for a pending skill change. */
export const pendingKey = (item) => `${item.name}@${item.scope}`;

/** True when the Skills viewport container has enough horizontal room for the side-by-side list + diff workbench. */
export function shouldUseSplitLayout(containerWidth) {
  return typeof containerWidth === "number" && Number.isFinite(containerWidth) && containerWidth >= SPLIT_MIN_WIDTH;
}

/** Keep the currently selected pending change when still present, otherwise select the first item. */
export function resolveSelectedKey(list, currentKey) {
  if (!Array.isArray(list) || list.length === 0) return null;
  if (currentKey && list.some((item) => pendingKey(item) === currentKey)) return currentKey;
  return pendingKey(list[0]);
}

/** Derive busy-state flags and status copy for one pending skill change card. */
export function busyState(busy, item) {
  const isAnyBusy = Boolean(busy && busy.key);
  const isItemBusy = Boolean(isAnyBusy && item && busy.key === pendingKey(item));
  const activeVerb = isItemBusy ? busy.verb : null;
  const statusText = activeVerb === "approve" ? "Approving…" : activeVerb === "reject" ? "Rejecting…" : null;
  return { isAnyBusy, isItemBusy, activeVerb, statusText };
}
