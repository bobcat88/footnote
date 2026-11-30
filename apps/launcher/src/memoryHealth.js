// Pure view logic for the Memory screen's health card (#312): the two lifetimes (`memory.handoff_ttl_hours`,
// `memory.session_ttl_days`), the last check's line, and the "Run now" outcome. Tested directly under `node --test`.
// The ranges mirror the engine's catalogue (`footnote options` also sends them as `range`; that wins when present).

export const HANDOFF_KEY = "memory.handoff_ttl_hours";
export const SESSION_KEY = "memory.session_ttl_days";
export const LAST_ARGS = ["memory", "health", "--last"];
export const RUN_ARGS = ["memory", "health"];

export const FIELDS = [
  { key: HANDOFF_KEY, id: "handoff", label: "Handoffs expire after", unit: "hours", range: [1, 8760], fallback: 48 },
  { key: SESSION_KEY, id: "session", label: "Session notes expire after", unit: "days", range: [1, 365], fallback: 14 },
];

const plural = (n, one, many = `${one}s`) => `${n.toLocaleString("en-US")} ${n === 1 ? one : many}`;

/** The field's allowed range: the engine's `range` for its option when it sent one, else the built-in one. */
export function rangeOf(field, option) {
  const r = option?.range;
  return Array.isArray(r) && r.length === 2 && r.every(Number.isInteger) ? r : field.range;
}

/** A typed value as a whole number inside the range, or the reason it is not. */
export function parseTtl(raw, [min, max], unit) {
  const text = String(raw ?? "").trim();
  if (!/^\d+$/.test(text)) return { ok: false, error: `Enter a whole number of ${unit}, ${min} to ${max}.` };
  const value = Number(text);
  if (value < min || value > max) return { ok: false, error: `Use ${min} to ${max} ${unit}.` };
  return { ok: true, value };
}

/** "48 hours (2 days)" for whole days of hours, "36 hours" otherwise; days stay days. */
export function lifetimeLabel(value, unit) {
  if (unit === "days") return plural(value, "day");
  return value >= 48 && value % 24 === 0 ? `${plural(value, "hour")} (${plural(value / 24, "day")})` : plural(value, "hour");
}

/** The line under a field: its range, and the saved value in days when hours make whole days ("1 to 8760 hours · 2 days"). */
export function rangeHint(value, unit, [min, max]) {
  const base = `${min} to ${max} ${unit}`;
  return unit === "hours" && value >= 48 && value % 24 === 0 ? `${base} · ${plural(value / 24, "day")}` : base;
}

/** The saved value of an option row (`footnote options`), or the field's default while the row is missing. */
export function optionValue(field, option) {
  const v = option?.value;
  return Number.isInteger(v) ? v : field.fallback;
}

/** How long ago `secs` (unix seconds) was, in words. */
export function relativeTime(secs, nowMs = Date.now()) {
  const diff = Math.max(0, Math.floor(nowMs / 1000 - secs));
  if (diff < 60) return "just now";
  const m = Math.floor(diff / 60);
  if (m < 60) return `${plural(m, "minute")} ago`;
  const h = Math.floor(m / 60);
  if (h < 48) return `${plural(h, "hour")} ago`;
  return `${plural(Math.floor(h / 24), "day")} ago`;
}

/** What one check retired, in a sentence: "1 handoff and 4 session notes", or "nothing". */
export function countsText(handoffs, sessions) {
  const parts = [];
  if (handoffs > 0) parts.push(plural(handoffs, "handoff"));
  if (sessions > 0) parts.push(plural(sessions, "session note"));
  return parts.length ? parts.join(" and ") : "nothing";
}

/**
 * The health line from `memory health --last`: `{state: "never" | "ok" | "error", text, detail}`.
 * `last` is the record (or null); a record with `error` is a failed run.
 */
export function describeLast(last, nowMs = Date.now()) {
  if (!last || typeof last !== "object") {
    return {
      state: "never",
      text: "Not checked yet",
      detail: "The check runs when Footnote's background service starts and once a day while it runs.",
    };
  }
  const when = Number.isFinite(last.ran_at) ? relativeTime(last.ran_at, nowMs) : null;
  if (typeof last.error === "string" && last.error) {
    return { state: "error", text: `Last check failed${when ? ` ${when}` : ""}`, detail: last.error };
  }
  const retired = countsText(last.handoffs ?? 0, last.sessions ?? 0);
  return {
    state: "ok",
    text: `Checked ${when ?? "earlier"}: retired ${retired}`,
    detail: retired === "nothing" ? "Nothing was past its lifetime." : "They stay as history; `footnote memory-restore <id>` brings one back.",
  };
}

/** The toast after "Run now", from the engine's report. */
export function runSummary(report) {
  const handoffs = report?.handoffs ?? 0;
  const sessions = report?.sessions ?? 0;
  return handoffs + sessions === 0
    ? "Memory check done: nothing was past its lifetime."
    : `Memory check done: retired ${countsText(handoffs, sessions)}.`;
}
