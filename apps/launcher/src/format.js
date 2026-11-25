const nf = new Intl.NumberFormat("en-GB");
export const num = (n) => (typeof n === "number" ? nf.format(n) : "–");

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
