// GGUF runtime providers (#1257): pure reads of `gguf_providers` in `footnote plugins list`. The benchmark block is data
// from a signed manifest: only what it records is shown, and runs on different hardware are never put side by side.

/** The engine's provider id rule (lowercase ASCII, digits, `-` `_` `.`; no option, dot-led name or `..`). */
export const safeProviderId = (id) => typeof id === "string" && /^[a-z0-9_][a-z0-9_.-]{0,127}$/.test(id) && !id.includes("..");

/** `{ active, providers }`, or null when the engine does not report providers (an older binary). */
export function ggufRuntimes(list) {
  const g = list?.gguf_providers;
  if (!g || !Array.isArray(g.providers)) return null;
  const providers = g.providers.filter((p) => p && typeof p === "object" && typeof p.id === "string");
  return providers.length ? { active: typeof g.active === "string" ? g.active : null, providers } : null;
}

export const runtimeName = (p) => (typeof p?.name === "string" && p.name ? p.name : p?.id ?? "");

export function trustLabel(p) {
  if (p.default) return "Open-source default: llama.cpp, MIT licence";
  if (p.trust === "release") return "Signed with a Footnote release key";
  if (p.trust === "publisher") return "Signed with a publisher key you chose to trust";
  return "Trust not reported";
}

const count = (v, digits = 0) => v.toLocaleString("en-US", { maximumFractionDigits: digits });
const METRICS = [
  { label: "Cold load", keys: ["cold_load_ms"], format: (v) => `${count(v, 1)} ms` },
  { label: "Warm throughput", keys: ["warm_texts_per_second"], format: (v) => `${count(v, 1)} texts/s` },
  // The receipt does not say this one was warm.
  { label: "Throughput", keys: ["texts_per_second"], format: (v) => `${count(v, 1)} texts/s` },
  { label: "Peak RSS", keys: ["peak_rss_mib"], format: (v) => `${count(v, 1)} MiB` },
  { label: "Cosine parity", keys: ["cosine_parity"], format: (v) => count(v, 6) },
  { label: "Logit parity", keys: ["logit_parity"], format: (v) => count(v, 6) },
];

const text = (v) => (typeof v === "string" ? v.trim().slice(0, 120) : "");

/** A benchmark receipt as `{ hardware, os, metrics: [{ label, value }] }`; null without a hardware or OS label, or without
 * any measured number. */
export function readBenchmark(b) {
  if (!b || typeof b !== "object" || Array.isArray(b)) return null;
  const hardware = text(b.hardware);
  const os = text(b.os);
  const metrics = [];
  for (const m of METRICS) {
    const value = m.keys.map((k) => b[k]).find((v) => typeof v === "number" && Number.isFinite(v) && v >= 0);
    if (value !== undefined) metrics.push({ label: m.label, value: m.format(value) });
  }
  return (hardware || os) && metrics.length ? { hardware, os, metrics } : null;
}

export const hardwareLabel = (b) => [b.hardware, b.os].filter(Boolean).join(" · ");

/** One entry per provider: `{ bench }` when it was measured on the reference hardware (the default's run, else the active
 * runtime's, else the first), `{ other }` naming the hardware of an unmatched run, else `{}`. */
export function matchedBenchmarks(providers) {
  const read = providers.map((p) => readBenchmark(p.benchmark));
  const at = (test) => read[providers.findIndex((p, i) => read[i] && test(p))];
  const reference = at((p) => p.default) ?? at((p) => p.active) ?? at(() => true);
  return read.map((bench) => {
    if (!bench) return {};
    return bench.hardware === reference.hardware && bench.os === reference.os ? { bench } : { other: hardwareLabel(bench) };
  });
}
