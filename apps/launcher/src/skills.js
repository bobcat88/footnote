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

/** Diff identity is separate from the stable card key used for selection. */
export const diffKey = (item) => JSON.stringify([item.name, item.scope, item.revision]);

export function createSkillDiffCache(fetchDiff) {
  let requested = new Set();
  let diffs = new Map();
  const listeners = new Set();
  const publish = (next) => {
    diffs = next;
    for (const listener of listeners) listener();
  };

  return {
    snapshot: () => diffs,
    canApprove(item, shownDiff) {
      return Array.isArray(shownDiff?.files) && shownDiff === diffs.get(diffKey(item));
    },
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    invalidate() {
      requested = new Set();
      if (diffs.size) publish(new Map());
    },
    async load(item) {
      const key = diffKey(item);
      const generation = requested;
      if (generation.has(key)) return;
      generation.add(key);
      let diff;
      try {
        const result = await fetchDiff(item);
        // The CLI reads whichever revision is pending when it runs.
        diff = Number.isSafeInteger(item.revision) && result && diffKey(result) === key
          ? result
          : { stale: true };
      } catch (error) {
        diff = { error: String(error) };
      }
      if (requested === generation) publish(new Map(diffs).set(key, diff));
    },
  };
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

/** Derive busy-state flags and status copy for one pending skill change card. */
export function busyState(busy, item) {
  const isAnyBusy = Boolean(busy && busy.key);
  const isItemBusy = Boolean(isAnyBusy && item && busy.key === pendingKey(item));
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

/** The props `SuggestionsCard` gives its `<Switch>` (#207): `checked`/`disabled` are the names `Switch` reads. */
export function suggestionSwitchProps({ on, busy, syncing, request }) {
  return { checked: on, disabled: Boolean(busy || syncing), label: "Prompt skill suggestions", onChange: request };
}
