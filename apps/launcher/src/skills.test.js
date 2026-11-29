// npm test
import { test } from "node:test";
import assert from "node:assert/strict";
import {
  SPLIT_MIN_WIDTH,
  busyState,
  createSkillDiffCache,
  diffKey,
  formatAgent,
  formatProvenance,
  pendingKey,
  resolveSelectedKey,
  shortSession,
  shouldUseSplitLayout,
  skillsPrereqState,
  suggestionSwitchProps,
} from "./skills.js";
import { fixtures } from "./fixtures.js";

const reviewItem = { name: "sample-skill", scope: "global", revision: 2 };
const reviewDiff = (item, text) => ({ ...item, files: [{ file: "SKILL.md", lines: [{ op: "+", text }] }] });

test("pending revisions share a list key but have distinct diff cache keys", () => {
  const first = reviewItem;
  const next = { ...first, revision: 3 };
  assert.equal(pendingKey(first), pendingKey(next));
  assert.notEqual(diffKey(first), diffKey(next));
  assert.notEqual(diffKey(first), diffKey({ ...first, scope: "sample-project" }));
  assert.equal(diffKey(first), diffKey({ ...first, reason: "Updated description" }));
});

test("refresh clears a shown diff and loads the next pending revision", async () => {
  const next = { ...reviewItem, revision: 3 };
  const cache = createSkillDiffCache(async (item) => reviewDiff(item, `Revision ${item.revision}`));
  await cache.load(reviewItem);
  const shown = cache.snapshot().get(diffKey(reviewItem));
  assert.equal(cache.canApprove(reviewItem, shown), true);
  assert.equal(cache.canApprove(next, shown), false);

  cache.invalidate();
  assert.equal(cache.snapshot().size, 0);
  assert.equal(cache.canApprove(reviewItem, shown), false);
  await cache.load(next);
  const fresh = cache.snapshot().get(diffKey(next));
  assert.equal(fresh.files[0].lines[0].text, "Revision 3");
  assert.equal(cache.canApprove(next, fresh), true);
  assert.equal(cache.snapshot().has(diffKey(reviewItem)), false);
});

test("a delayed diff cannot overwrite a new fetch for the same revision after invalidation", async () => {
  const delayed = Promise.withResolvers();
  const fresh = reviewDiff(reviewItem, "Fresh result");
  let reads = 0;
  const cache = createSkillDiffCache(async () => (++reads === 1 ? delayed.promise : fresh));
  const oldLoad = cache.load(reviewItem);
  await cache.load({ ...reviewItem });
  assert.equal(reads, 1);

  cache.invalidate();
  await cache.load(reviewItem);
  assert.equal(reads, 2);
  assert.equal(cache.snapshot().get(diffKey(reviewItem)), fresh);

  delayed.resolve(reviewDiff(reviewItem, "Earlier result"));
  await oldLoad;
  assert.equal(cache.snapshot().get(diffKey(reviewItem)), fresh);
});

test("a superseded request cannot populate the cache after a pending revision changes", async () => {
  const delayed = Promise.withResolvers();
  const next = { ...reviewItem, revision: 3 };
  const fresh = reviewDiff(next, "Current revision");
  const cache = createSkillDiffCache(async (item) => (item === reviewItem ? delayed.promise : fresh));
  const oldLoad = cache.load(reviewItem);
  cache.invalidate();
  await cache.load(next);

  delayed.resolve(reviewDiff(reviewItem, "Earlier revision"));
  await oldLoad;
  assert.equal(cache.snapshot().get(diffKey(next)), fresh);
  assert.equal(cache.snapshot().has(diffKey(reviewItem)), false);
});

test("a diff response for a different pending item shows stale feedback and cannot be approved", async () => {
  for (const other of [
    { ...reviewItem, revision: 3 },
    { ...reviewItem, scope: "sample-project" },
    { ...reviewItem, name: "another-skill" },
  ]) {
    const cache = createSkillDiffCache(async () => reviewDiff(other, "Different change"));
    await cache.load(reviewItem);
    const shown = cache.snapshot().get(diffKey(reviewItem));
    assert.deepEqual(shown, { stale: true });
    assert.equal(cache.canApprove(reviewItem, shown), false);
    assert.equal(cache.snapshot().has(diffKey(other)), false);
  }
});

test("formatProvenance formats full, partial, and legacy fallback attribution cleanly", () => {
  const full = formatProvenance({
    agent: "claude-code",
    model: "claude-opus-5-5",
    session: "8c41d07e-2a9f-4c11-9b04",
  });
  assert.equal(full.hasSpecific, true);
  assert.equal(full.agent, "Claude Code");
  assert.equal(full.model, "claude-opus-5-5");
  assert.equal(full.shortSession, "8c41d07e");
  assert.equal(full.summary, "Proposed by Claude Code (claude-opus-5-5, session 8c41d07e)");

  const modelOnly = formatProvenance({ model: "gpt-6.1-terra", agent: "", session: "unknown" });
  assert.equal(modelOnly.hasSpecific, true);
  assert.equal(modelOnly.agent, null);
  assert.equal(modelOnly.model, "gpt-6.1-terra");
  assert.equal(modelOnly.shortSession, null);
  assert.equal(modelOnly.summary, "Proposed by an agent (gpt-6.1-terra)");

  const legacy = formatProvenance({ by: "agent", at: "2026-11-21T16:42:10Z" });
  assert.equal(legacy.hasSpecific, false);
  assert.equal(legacy.agent, null);
  assert.equal(legacy.model, null);
  assert.equal(legacy.session, null);
  assert.equal(legacy.summary, "Proposed by an agent");
});

test("formatAgent and shortSession normalize known agents and ignore unknown/empty values", () => {
  assert.equal(formatAgent("claude"), "Claude Code");
  assert.equal(formatAgent("CODEX"), "Codex");
  assert.equal(formatAgent("custom-agent"), "custom-agent");
  assert.equal(formatAgent("unknown"), null);
  assert.equal(formatAgent("   "), null);
  assert.equal(shortSession("019a4c2e-5b1d-7f20"), "019a4c2e");
  assert.equal(shortSession("unknown"), null);
  assert.equal(shortSession(null), null);
});

test("split layout threshold and selection continuity behave cleanly across narrow and wide viewports", () => {
  assert.equal(shouldUseSplitLayout(760), false);
  assert.equal(shouldUseSplitLayout(SPLIT_MIN_WIDTH - 1), false);
  assert.equal(shouldUseSplitLayout(SPLIT_MIN_WIDTH), true);
  assert.equal(shouldUseSplitLayout(1688), true);
  assert.equal(shouldUseSplitLayout(NaN), false);

  const items = [
    { name: "css-transitions", scope: "global" },
    { name: "release-checklist", scope: "atlas-api" },
  ];
  assert.equal(resolveSelectedKey([], "css-transitions@global"), null);
  assert.equal(resolveSelectedKey(items, null), "css-transitions@global");
  assert.equal(resolveSelectedKey(items, "release-checklist@atlas-api"), "release-checklist@atlas-api");
  assert.equal(resolveSelectedKey(items, "removed@global"), "css-transitions@global");
});

test("busyState isolates the active card and disables siblings during in-flight actions", () => {
  const first = { name: "css-transitions", scope: "global" };
  const second = { name: "release-checklist", scope: "atlas-api" };
  const busy = { key: pendingKey(first), verb: "approve" };

  const active = busyState(busy, first);
  assert.equal(active.isAnyBusy, true);
  assert.equal(active.isItemBusy, true);
  assert.equal(active.activeVerb, "approve");
  assert.equal(active.statusText, "Approving…");

  const sibling = busyState(busy, second);
  assert.equal(sibling.isAnyBusy, true);
  assert.equal(sibling.isItemBusy, false);
  assert.equal(sibling.activeVerb, null);
  assert.equal(sibling.statusText, null);

  const rejecting = busyState({ key: pendingKey(second), verb: "reject" }, second);
  assert.equal(rejecting.statusText, "Rejecting…");

  const idle = busyState(null, first);
  assert.equal(idle.isAnyBusy, false);
  assert.equal(idle.isItemBusy, false);
  assert.equal(idle.statusText, null);
});

test("fixtures provide specific provenance for pending skills and a slow_approve mock state", () => {
  const pending = fixtures.ok["memory-review"].skills_pending;
  assert.ok(pending.length >= 3);
  for (const item of pending) {
    const prov = formatProvenance(item);
    assert.equal(prov.hasSpecific, true, `expected provenance on fixture ${item.name}`);
    assert.ok(prov.agent, `expected agent on fixture ${item.name}`);
  }
  assert.ok(fixtures.slow_approve, "expected slow_approve mock fixture state");
  assert.ok(fixtures.slow_approve["skills approve"]._delayMs >= 500);
  assert.ok(fixtures.slow_approve["skills reject"]._delayMs >= 500);
});

test("skillsPrereqState flags missing suggestions or themes only when rewrite is enabled", () => {
  const rewriteOff = skillsPrereqState({
    rewriteOpt: { value: false },
    skillsOpt: { value: false },
    skillsList: { themes: [], detected: [] },
  });
  assert.equal(rewriteOff.needsSetup, false);

  const bothMissing = skillsPrereqState({
    rewriteOpt: { value: true },
    skillsOpt: { value: false, locked: false },
    skillsList: { themes: [], detected: [{ theme: "agents", skills: 25, indexed: false }] },
  });
  assert.equal(bothMissing.needsSetup, true);
  assert.equal(bothMissing.missingSuggestions, true);
  assert.equal(bothMissing.missingThemes, true);
  assert.equal(bothMissing.actionLabel, "Turn on & sync skills");
  assert.equal(bothMissing.unindexedDetectedCount, 25);

  const onlySuggestionsOff = skillsPrereqState({
    rewriteOpt: { value: true },
    skillsOpt: { value: false, locked: false },
    skillsList: { themes: [{ theme: "agents", skills: 12 }], detected: [] },
  });
  assert.equal(onlySuggestionsOff.needsSetup, true);
  assert.equal(onlySuggestionsOff.missingSuggestions, true);
  assert.equal(onlySuggestionsOff.missingThemes, false);
  assert.equal(onlySuggestionsOff.actionLabel, "Turn on skill suggestions");

  const onlyThemesMissing = skillsPrereqState({
    rewriteOpt: { value: true },
    skillsOpt: { value: true, locked: false },
    skillsList: { themes: [], detected: [{ theme: "claude-codex", skills: 10, indexed: false }] },
  });
  assert.equal(onlyThemesMissing.needsSetup, true);
  assert.equal(onlyThemesMissing.missingSuggestions, false);
  assert.equal(onlyThemesMissing.missingThemes, true);
  assert.equal(onlyThemesMissing.actionLabel, "Index local skills");

  const ready = skillsPrereqState({
    rewriteOpt: { value: true },
    skillsOpt: { value: true, locked: false },
    skillsList: {
      themes: [{ theme: "agents", skills: 12 }, { theme: "claude-codex", skills: 8 }],
      detected: [{ theme: "agents", skills: 12, indexed: true }],
    },
  });
  assert.equal(ready.needsSetup, false);
  assert.equal(ready.totalIndexedSkills, 20);

  const lockedOff = skillsPrereqState({
    rewriteOpt: { value: true },
    skillsOpt: { value: false, locked: true },
    skillsList: { themes: [{ theme: "agents", skills: 10 }], detected: [] },
  });
  assert.equal(lockedOff.needsSetup, true);
  assert.equal(lockedOff.skillsLocked, true);
  assert.match(lockedOff.message, /company/i);
});

test("suggestions switch uses the props Switch reads (#207)", () => {
  const asked = [];
  const request = (next) => asked.push(next);
  const props = suggestionSwitchProps({ on: true, busy: false, syncing: false, request });
  assert.equal(props.checked, true);
  assert.equal(props.disabled, false);
  assert.equal(props.label, "Prompt skill suggestions");
  // Switch's click handler is onChange(!checked): turning suggestions off must ask for false.
  props.onChange(!props.checked);
  assert.deepEqual(asked, [false]);
  assert.equal(suggestionSwitchProps({ on: true, busy: true, syncing: false, request }).disabled, true);
  assert.equal(suggestionSwitchProps({ on: false, busy: false, syncing: true, request }).disabled, true);
  assert.equal(suggestionSwitchProps({ on: false, busy: false, syncing: false, request }).checked, false);
});

test("every <Switch> in the launcher uses checked/disabled, never on/busy (#207)", async () => {
  const { readdirSync, readFileSync } = await import("node:fs");
  const dir = new URL(".", import.meta.url);
  for (const f of readdirSync(dir).filter((n) => n.endsWith(".jsx"))) {
    const src = readFileSync(new URL(f, dir), "utf8");
    for (const m of src.matchAll(/<Switch\b[\s\S]*?\/>/g)) {
      assert.doesNotMatch(m[0], /\s(on|busy)=/, `${f}: ${m[0].slice(0, 60)}`);
    }
  }
});
