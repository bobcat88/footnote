const nf = new Intl.NumberFormat("en-GB");
export const num = (n) => (typeof n === "number" ? nf.format(n) : "–");
export const usd = new Intl.NumberFormat("en-US", { style: "currency", currency: "USD", maximumFractionDigits: 2 });
/** Format a USD amount, falling back to `"–"` when the value is missing or non-finite. */
export const formatUsd = (v) => (typeof v === "number" && Number.isFinite(v) ? usd.format(v) : "–");
/** Token count with a k, M or B suffix (`1500` -> `"1.5k"`); below 1,000 keeps exact `num(n)`. */
export const tokens = (n) => (n >= 1e9 ? `${(n / 1e9).toFixed(2)}B` : n >= 1e6 ? `${(n / 1e6).toFixed(1)}M` : n >= 1e3 ? `${(n / 1e3).toFixed(1)}k` : num(n));

/** Cut text to `max` characters on a word, with an ellipsis. */
export function clip(text, max) {
  const s = String(text ?? "");
  if (s.length <= max) return s;
  const cut = s.slice(0, max);
  const space = cut.lastIndexOf(" ");
  return `${(space > max * 0.6 ? cut.slice(0, space) : cut).replace(/[\s,.;:–-]+$/, "")}…`;
}

/** First sentence or line of `text`, clipped to 140 characters; `null` and `undefined` give `""`. */
export const nameOf = (text) => clip(String(text ?? "").split(/(?<=[.!?])\s|\n/)[0], 140);

/** Compact count above `threshold` (`15804` -> `"15.8K"`, `1250000` -> `"1.3M"`); below threshold keeps exact `num(n)`. */
export function compactNum(n, threshold = 10_000) {
  if (typeof n !== "number" || !Number.isFinite(n)) return "–";
  const abs = Math.abs(n);
  if (abs < threshold) return num(n);
  const sign = n < 0 ? "−" : "";
  const fmt = (v, unit) => {
    const s = v >= 100 ? String(Math.round(v)) : v.toFixed(1).replace(/\.0$/, "");
    return `${sign}${s}${unit}`;
  };
  if (abs >= 999_950_000) return fmt(abs / 1e9, "B");
  if (abs >= 999_950) return fmt(abs / 1e6, "M");
  return fmt(abs / 1e3, "K");
}

/** Format byte sizes (`44000000` as `44 MB` in SI, or `1.8 MB` with `{ binary: true }`). */
export function formatBytes(bytes, { binary = false } = {}) {
  if (typeof bytes !== "number" || !Number.isFinite(bytes) || bytes < 0) return "–";
  if (binary) {
    if (bytes < 1024) return `${num(bytes)} B`;
    if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1).replace(/\.0$/, "")} KB`;
    if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1).replace(/\.0$/, "")} MB`;
    return `${(bytes / (1024 * 1024 * 1024)).toFixed(2).replace(/\.00$/, "")} GB`;
  }
  if (bytes >= 1e9) return `${(bytes / 1e9).toFixed(1).replace(/\.0$/, "")} GB`;
  if (bytes >= 1e6) return `${num(Math.round(bytes / 1e6))} MB`;
  if (bytes >= 1e3) return `${num(Math.round(bytes / 1e3))} KB`;
  return `${num(bytes)} B`;
}

/** Sum all token buckets (input, output, cache read/write) for a usage row. */
export const sumTokens = (t) =>
  t ? (t.input ?? 0) + (t.output ?? 0) + (t.cache_read ?? 0) + (t.cache_write_5m ?? 0) + (t.cache_write_1h ?? 0) : 0;

const MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
/** `2026-11-16` as `16 Nov`. */
export const shortDate = (iso) => {
  const [, m, d] = iso.split("-").map(Number);
  return `${d} ${MONTHS[m - 1]}`;
};
