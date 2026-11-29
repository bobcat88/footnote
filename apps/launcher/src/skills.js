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

/** Stable key of one pending skill change. With its revision: a change replaced by a newer one is a new card, with its
 * own diff, never the diff cached for the one it replaced (#298). */
export const pendingKey = (item) => `${item.name}@${item.scope}#${item.revision}`;

/** True when a change's diff must be read: not read yet, or the last read failed (a failure is retried, never kept). */
export const needsDiff = (entry) => !entry || Boolean(entry.error);

/** Whether Approve and Reject may act on a pending change (#298): only once the diff of that very revision has loaded
 * and is on screen (`shown`). Otherwise `reason` says what is missing; `howToShow` names the action that shows it. */
export function decisionGate(item, entry, { shown, howToShow = "Open the diff" }) {
  const off = (reason) => ({ allowed: false, reason });
  if (!shown) return off(`${howToShow} to review this revision first`);
  if (!entry) return off("Loading the diff of this revision…");
  if (entry.error) return off("The diff did not load: try again before deciding");
  if (entry.revision !== item.revision) return off(otherRevisionNote(entry, item.revision));
  return { allowed: true, reason: null };
}

/** Said beside a diff (and as the decisions' reason) when it is of another revision than its change's card (#298). */
export const otherRevisionNote = (entry, revision) =>
  `This diff is of revision ${entry.revision}, not ${revision}: refresh to review the current change`;

/** Where each layout shows a change's diff (#298): a narrow card while open, a wide card only while selected (its diff
 * is then the pane's), the wide detail pane always, a Review Inbox card while open. */
const LAYOUTS = {
  narrow: ({ open }) => ({ shown: open, howToShow: "Show the changes" }),
  wide: ({ selected }) => ({ shown: selected, howToShow: "Select this change" }),
  pane: () => ({ shown: true }),
  inbox: ({ open }) => ({ shown: open, howToShow: "Inspect the diff" }),
};

/** `decisionGate` for a change's card in `layout` ("narrow" | "wide" | "pane" | "inbox"). */
export function gateFor(item, entry, { layout, ...where }) {
  const shownIn = LAYOUTS[layout];
  if (!shownIn) throw new Error(`unknown review layout: ${layout}`);
  return decisionGate(item, entry, shownIn(where));
}

/** Just before Approve or Reject is sent, the change's diff is read again (`fresh`, `{ error }` when that read failed):
 * the decision goes out only if it is still the revision shown. Otherwise `note` says why nothing was sent (#298). */
export function recheck(item, fresh) {
  if (fresh.error) {
    const what = `revision ${item.revision} of ${item.name}`;
    return { send: false, note: `Could not check that ${what} still waits, so nothing was sent: ${fresh.error}` };
  }
  if (fresh.revision !== item.revision) {
    return { send: false, note: `${item.name} was replaced by revision ${fresh.revision}: review it first` };
  }
  return { send: true, note: null };
}

/** `diffs` with `key` loading again (a retried diff); `diffs` itself when it is not cached. */
export const reloadingDiff = (diffs, key) => (diffs[key] === undefined ? diffs : { ...diffs, [key]: undefined });

/** `diffs` with the answer for `key`, unless its change is no longer listed (`keys`): a diff asked for before a refresh
 * or a decision must not come back after the cleanup (#298). */
export const storeDiff = (diffs, keys, key, entry) => (keys.has(key) ? { ...diffs, [key]: entry } : diffs);

/** The cached diffs of the changes whose keys are in `keys` (those listed now); `diffs` itself when none is dropped. */
export function keepDiffs(diffs, keys) {
  const kept = Object.entries(diffs).filter(([key]) => keys.has(key));
  return kept.length === Object.keys(diffs).length ? diffs : Object.fromEntries(kept);
}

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

/** Derive busy-state flags and status copy for one pending skill change card. `reading`: the list is being read again,
 * so no card may be decided, since it may show a change already replaced (#298). */
export function busyState(busy, item, reading = false) {
  const deciding = Boolean(busy && busy.key);
  const isAnyBusy = deciding || Boolean(reading);
  const isItemBusy = Boolean(deciding && item && busy.key === pendingKey(item));
  const activeVerb = isItemBusy ? busy.verb : null;
  const statusText = activeVerb === "approve" ? "Approving…" : activeVerb === "reject" ? "Rejecting…" : null;
  return { isAnyBusy, isItemBusy, activeVerb, statusText };
}

/** Summarize prerequisite readiness for skill rewriting (`memory.skills` + indexed themes). */
export function skillsPrereqState({ rewriteOpt, skillsOpt, skillsList }) {
  const rewriteOn = rewriteOpt?.value === true;
  const skillsOn = skillsOpt?.value === true;
  const skillsLocked = Boolean(skillsOpt?.locked);
  const themes = Array.isArray(skillsList?.themes) ? skillsList.themes : [];
  const detected = Array.isArray(skillsList?.detected) ? skillsList.detected : [];
  const totalIndexedSkills = themes.reduce((acc, t) => acc + Number(t?.skills ?? 0), 0);
  const unindexedDetected = detected.filter((d) => !d.indexed && Number(d?.skills ?? 0) > 0);
  const unindexedDetectedCount = unindexedDetected.reduce((acc, d) => acc + Number(d?.skills ?? 0), 0);
  const missingSuggestions = !skillsOn;
  const missingThemes = themes.length === 0;
  const needsSetup = rewriteOn && (missingSuggestions || missingThemes);

  let actionLabel = "Refresh skill folders";
  if (missingSuggestions && missingThemes) {
    actionLabel = skillsLocked ? "Index local skills" : "Turn on & sync skills";
  } else if (missingSuggestions) {
    actionLabel = "Turn on skill suggestions";
  } else if (missingThemes) {
    actionLabel = "Index local skills";
  }

  let message = null;
  if (needsSetup) {
    if (missingSuggestions && missingThemes) {
      message = skillsLocked
        ? "Skill suggestions are locked by your company and no skill themes are indexed, so agents will not be asked to fix failing skills."
        : "Agents can only propose fixes for skills Footnote suggests. Turn on skill suggestions and index your local skill folders so rewrites can trigger.";
    } else if (missingSuggestions) {
      message = skillsLocked
        ? "Skill suggestions are turned off by your company policy, so Footnote cannot suggest or watch skills for rewrites."
        : "Skill rewriting is on, but prompt skill suggestions (`memory.skills`) are off, so no skill is suggested or watched yet.";
    } else {
      message = detected.length > 0
        ? `No skill themes are indexed yet (${detected.length} local folder${detected.length === 1 ? "" : "s"} detected). Sync them once so Footnote can suggest and watch them.`
        : "No skill themes are indexed yet. Index a folder of SKILL.md files (e.g. ~/.claude/skills) so Footnote can suggest and watch them.";
    }
  }

  return {
    rewriteOn,
    skillsOn,
    skillsLocked,
    themes,
    detected,
    totalIndexedSkills,
    unindexedDetectedCount,
    missingSuggestions,
    missingThemes,
    needsSetup,
    actionLabel,
    message,
  };
}
