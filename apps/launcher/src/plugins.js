// Pure helpers for the Plugins screen (#388): status, policy, sizes, times, consent and upgrade summaries.
// DOM-free so `node --test` checks every rule; the fields are those of `footnote plugins list|install|upgrade`.
import { num } from "./format.js";

/** Badge label and tone for each plugin status. Tone picks the badge colour: ok, warn, bad, info or idle. */
export const STATUS = {
  verified: { label: "Verified", tone: "ok" },
  none: { label: "Not installed", tone: "idle" },
  update: { label: "Update needed", tone: "warn" },
  abi: { label: "ABI mismatch", tone: "bad" },
  blocked: { label: "Blocked by policy", tone: "bad" },
  preapproved: { label: "Pre-approved", tone: "info" },
  check: { label: "Needs check", tone: "warn" },
};

/** The status of one `plugins list` row, most serious first. */
export function pluginStatus(p) {
  if (!p) return "none";
  const action = p.policy?.action;
  if (action === "forbid" || p.policy?.error) return "blocked";
  if (p.installed) {
    if (p.abi_mismatch) return "abi";
    if (p.needs_upgrade) return "update";
    return p.verified ? "verified" : "check";
  }
  return action === "pre_approve" ? "preapproved" : "none";
}

/** The company policy's words for a plugin, or null when the plugin is simply allowed. */
export function policyLabel(policy) {
  if (!policy) return null;
  if (policy.error) return `The plugin policy file cannot be read: ${policy.error}`;
  const reason = typeof policy.reason === "string" && policy.reason.trim() ? policy.reason.trim() : null;
  if (policy.action === "forbid") return reason ? `Blocked by your company: ${reason}` : "Blocked by your company.";
  if (policy.action === "pre_approve") return reason ? `Pre-approved by your company: ${reason}` : "Pre-approved by your company.";
  return null;
}

/** Whether Install may run: not installed, and no company policy forbids it or fails to read. */
export function canInstall(p) {
  return Boolean(p) && !p.installed && pluginStatus(p) !== "blocked";
}

/** `44000000` as `44 MB`, `950000` as `950 KB`; unknown as an en dash. */
export function formatBytes(bytes) {
  if (typeof bytes !== "number" || !Number.isFinite(bytes) || bytes < 0) return "–";
  if (bytes >= 1e9) return `${(bytes / 1e9).toFixed(1).replace(/\.0$/, "")} GB`;
  if (bytes >= 1e6) return `${num(Math.round(bytes / 1e6))} MB`;
  if (bytes >= 1e3) return `${num(Math.round(bytes / 1e3))} KB`;
  return `${num(bytes)} B`;
}

const MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/** A UNIX time in seconds as `just now`, `12 min ago`, `5 h ago`, or `8 Dec 2026` past a day; `never` when missing. */
export function formatVerified(secs, nowMs = Date.now()) {
  if (typeof secs !== "number" || !Number.isFinite(secs) || secs <= 0) return "never";
  const ago = Math.max(0, Math.floor(nowMs / 1000) - secs);
  if (ago < 60) return "just now";
  if (ago < 3600) return `${Math.floor(ago / 60)} min ago`;
  if (ago < 86_400) return `${Math.floor(ago / 3600)} h ago`;
  const d = new Date(secs * 1000);
  return `${d.getUTCDate()} ${MONTHS[d.getUTCMonth()]} ${d.getUTCFullYear()}`;
}

/** Whether a source is an HTTPS address, the only kind the window shows as a source link. */
export const isHttps = (url) => typeof url === "string" && /^https:\/\/[^\s/]+/i.test(url);

/** The verification the engine promises for an offer, split into the checks the panel lists. */
export function verificationChecks(text) {
  const s = String(text ?? "");
  const key = s.match(/key id ([0-9a-f, ]+)\)/i)?.[1]?.trim() ?? null;
  return {
    signature: /ed25519/i.test(s),
    keyId: key || null,
    sha256: /sha-256/i.test(s),
    pinned: /pinned in this engine/i.test(s),
    text: s,
  };
}

/** What the consent panel shows for a `plugins install <id>` answer without `--yes`, or null for any other answer. */
export function consentSummary(offer) {
  if (!offer?.needs_consent || !offer.plugin) return null;
  const p = offer.plugin;
  return {
    id: p.id,
    name: p.name ?? p.id,
    purpose: p.purpose ?? "",
    reason: p.reason ?? p.trigger ?? "",
    version: p.version ?? null,
    abi: p.abi_version ?? null,
    platform: p.platform ?? null,
    size: formatBytes(p.size_bytes),
    source: p.source ?? null,
    httpsSource: isHttps(p.source),
    checks: verificationChecks(p.verification),
    command: p.command ?? `footnote plugins install ${p.id} --yes`,
  };
}

/** The pending upgrades of `plugins upgrade` without `--yes`, with their total size, and what has already settled. */
export function upgradeSummary(res) {
  const pending = Array.isArray(res?.pending) ? res.pending : [];
  const failed = Array.isArray(res?.failed) ? res.failed : [];
  const upgraded = Array.isArray(res?.upgraded) ? res.upgraded : [];
  const upToDate = Array.isArray(res?.up_to_date) ? res.up_to_date : [];
  const bytes = pending.reduce((n, u) => n + (typeof u.size_bytes === "number" ? u.size_bytes : 0), 0);
  return {
    pending,
    failed,
    upgraded,
    upToDate,
    totalSize: formatBytes(bytes),
    needsConsent: pending.length > 0,
    nothingToDo: pending.length === 0 && failed.length === 0 && upgraded.length === 0,
  };
}

/** Whether any installed plugin must be upgraded to this engine (version or ABI). */
export function anyNeedsUpgrade(plugins) {
  return (plugins ?? []).some((p) => p?.installed && (p.needs_upgrade || p.abi_mismatch));
}

/** Whether a remove answer leaves the file in place until Footnote's workers restart. */
export function restartNeeded(res) {
  return Boolean(res?.restart_required || res?.live_worker_blocks_removal);
}

/** The `jobs` kind a plugin's download reports under: the engine's `job_kind` for a `plugins list` row, else the kind an
 * engine without it uses (the GPU add-on keeps its own, #677). */
export function jobKind(pluginOrId) {
  if (typeof pluginOrId?.job_kind === "string" && pluginOrId.job_kind) return pluginOrId.job_kind;
  const id = typeof pluginOrId === "string" ? pluginOrId : pluginOrId?.id;
  return id === "gpu-vulkan" ? "gpu.download" : `plugins.${id}`;
}

/** The running download of a plugin (a `plugins list` row or its id) in a `jobs` answer, or null. */
export function pluginJob(jobs, pluginOrId) {
  const list = Array.isArray(jobs) ? jobs : jobs?.jobs ?? [];
  const kind = jobKind(pluginOrId);
  return list.find((j) => j?.kind === kind && j.state === "running") ?? null;
}

/** Download progress as a whole percent, or null while the size is unknown. */
export function progressPercent(job) {
  if (!job?.total) return null;
  return Math.max(0, Math.min(100, Math.round((100 * (job.done ?? 0)) / job.total)));
}

/** The result line after `plugins verify` (one plugin or all), as { ok, text }. */
export function verifySummary(res) {
  if (!res) return null;
  if (Array.isArray(res.plugins)) {
    if (res.plugins.length === 0) return { ok: true, text: "No plugin is installed, so there is nothing to verify." };
    const bad = res.plugins.filter((r) => !r.verified);
    if (bad.length === 0) {
      return { ok: true, text: `${res.plugins.length === 1 ? "The installed plugin matches" : `All ${res.plugins.length} installed plugins match`} this engine and the SHA-256 recorded at install.` };
    }
    return { ok: false, text: bad.map((r) => `${r.id}: ${r.error ?? "verification failed"}`).join(" ") };
  }
  if (res.verified) {
    const sha = typeof res.sha256 === "string" ? `${res.sha256.slice(0, 12)}…` : "recorded";
    return { ok: true, text: `${res.id} verified: version ${res.version}, ABI ${res.abi_version}, SHA-256 ${sha}.` };
  }
  return { ok: false, text: `${res.id ?? "plugin"}: ${res.error ?? "verification failed"}` };
}
