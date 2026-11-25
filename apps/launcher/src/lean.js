// Pure state helpers and config commands for the Usage screen Lean B controls (#119).

export const LEAN_PROSE_VALUES = ["off", "lite", "full", "ultra"];

export const LEAN_TIERS = [
  {
    value: "off",
    level: 1,
    label: "Code only",
    summary: "Code rules only; reply prose stays unchanged.",
  },
  {
    value: "lite",
    level: 2,
    label: "Lite",
    summary: "Code rules plus light reply trimming.",
  },
  {
    value: "full",
    level: 3,
    label: "Full (default)",
    summary: "Code rules plus standard concise replies.",
  },
  {
    value: "ultra",
    level: 4,
    label: "Ultra",
    summary: "Code rules plus maximum reply compression.",
  },
];

export const LEAN_EXCLUSION_NOTE =
  "Experimental. Never compresses docs, commits, PR/issue bodies, changelog entries, release notes, user-facing text, or safety warnings.";

/** Extract Lean B UI state across all 5 states from `footnote options`. */
export function leanView(optionsPayload) {
  const list = Array.isArray(optionsPayload) ? optionsPayload : optionsPayload?.options ?? [];
  const rulesOpt = list.find((o) => o?.key === "memory.lean_rules") ?? null;
  const proseOpt = list.find((o) => o?.key === "memory.lean_prose") ?? null;
  const supported = Boolean(rulesOpt && proseOpt);
  const enabled = rulesOpt?.value === true;
  const prose = LEAN_PROSE_VALUES.includes(proseOpt?.value) ? proseOpt.value : "full";
  const tier = LEAN_TIERS.find((t) => t.value === prose) ?? LEAN_TIERS[2];
  const activeBars = enabled ? tier.level : 0;
  const stateKey = !enabled ? "off" : prose === "off" ? "code" : prose;
  const stateLabel = enabled ? tier.label : "Off";
  const locked = Boolean(rulesOpt?.locked || proseOpt?.locked);
  const policyReason = rulesOpt?.reason || proseOpt?.reason || null;
  return {
    supported,
    enabled,
    prose,
    activeBars,
    stateKey,
    stateLabel,
    locked,
    policyReason,
    tier,
    gain: rulesOpt?.gain ?? null,
    cost: rulesOpt?.cost ?? null,
  };
}

/** Wrap forward or backward to the next Lean B prose tier. */
export function nextLeanTier(currentProse, step = 1) {
  const at = LEAN_PROSE_VALUES.indexOf(currentProse);
  const idx = at >= 0 ? at : 2;
  const len = LEAN_PROSE_VALUES.length;
  return LEAN_PROSE_VALUES[((idx + step) % len + len) % len];
}

/** Command sequence to flip Lean B on/off without altering `memory.lean_prose`. */
export function leanCommandsForToggle(nextEnabled) {
  return [["config", "set", "memory.lean_rules", nextEnabled ? "true" : "false"]];
}

/** Command sequence to set a validated Lean B prose tier (enabling Lean B if off). */
export function leanCommandsForTier(tier, currentlyEnabled = true) {
  if (!LEAN_PROSE_VALUES.includes(tier)) {
    throw new Error(`Invalid Lean B prose tier: ${String(tier)}`);
  }
  const cmds = [["config", "set", "memory.lean_prose", tier]];
  if (!currentlyEnabled) cmds.push(["config", "set", "memory.lean_rules", "true"]);
  return cmds;
}

/** Command sequence for clicking or stepping the clickable effort pictogram. */
export function leanCommandsForPictoClick(view, step = 1) {
  if (!view?.enabled) return leanCommandsForToggle(true);
  return leanCommandsForTier(nextLeanTier(view.prose, step), true);
}
