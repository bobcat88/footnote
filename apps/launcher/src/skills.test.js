// npm test
import { test } from "node:test";
import assert from "node:assert/strict";
import {
  SPLIT_MIN_WIDTH,
  busyState,
  decisionGate,
  formatAgent,
  formatProvenance,
  gateFor,
  keepDiffs,
  needsDiff,
  pendingKey,
  recheck,
  reloadingDiff,
  resolveSelectedKey,
  shortSession,
  shouldUseSplitLayout,
  skillsPrereqState,
  storeDiff,
} from "./skills.js";
import { fixtures } from "./fixtures.js";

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
    { name: "css-transitions", scope: "global", revision: 3 },
    { name: "release-checklist", scope: "atlas-api", revision: 2 },
  ];
  assert.equal(resolveSelectedKey([], "css-transitions@global#3"), null);
  assert.equal(resolveSelectedKey(items, null), "css-transitions@global#3");
  assert.equal(resolveSelectedKey(items, "release-checklist@atlas-api#2"), "release-checklist@atlas-api#2");
  assert.equal(resolveSelectedKey(items, "removed@global#1"), "css-transitions@global#3");
  // A selected change replaced by a newer revision counts as gone, like a settled one.
  assert.equal(resolveSelectedKey(items, "release-checklist@atlas-api#1"), "css-transitions@global#3");
});

test("pendingKey tells revisions of one skill apart, so a replaced change never shows the old diff (#298)", () => {
  const shown = { name: "foo", scope: "global", revision: 2 };
  const replacing = { ...shown, revision: 3 };
  assert.notEqual(pendingKey(replacing), pendingKey(shown));
  assert.equal(pendingKey(replacing), "foo@global#3");
  assert.notEqual(pendingKey({ ...shown, scope: "atlas-api" }), pendingKey(shown));
});

test("keepDiffs drops the cached diffs of changes no longer listed, a replaced revision's included (#298)", () => {
  const replaced = { name: "foo", scope: "global", revision: 2 };
  const listed = [{ ...replaced, revision: 3 }, { name: "bar", scope: "atlas-api", revision: 1 }];
  const keys = new Set(listed.map(pendingKey));
  const bar = { [pendingKey(listed[1])]: { files: [] } };
  assert.deepEqual(keepDiffs({ [pendingKey(replaced)]: { files: [] }, ...bar }, keys), bar);
  assert.equal(keepDiffs(bar, keys), bar, "nothing to drop: the same object, so no re-render");
  assert.deepEqual(keepDiffs(bar, new Set()), {});
});

test("needsDiff reads a diff again after a failed read, never keeping the failure for good (#298)", () => {
  assert.equal(needsDiff(undefined), true, "not read yet");
  assert.equal(needsDiff({ files: [] }), false, "read: cached");
  assert.equal(needsDiff({ error: "engine busy" }), true, "failed: read again");
});

test("decisionGate opens Approve and Reject only once this revision's own diff is loaded and shown (#298)", () => {
  const item = { name: "foo", scope: "global", revision: 3 };
  const loaded = { revision: 3, files: [] };
  const off = (entry, shown, how) => decisionGate(item, entry, { shown, howToShow: how });
  assert.deepEqual(off(undefined, false), { allowed: false, reason: "Open the diff to review this revision first" });
  assert.equal(off(loaded, false).allowed, false, "loaded but not on screen (closed, or not the selected change)");
  assert.equal(off(loaded, false, "Select this change").reason, "Select this change to review this revision first");
  assert.deepEqual(off(undefined, true), { allowed: false, reason: "Loading the diff of this revision…" });
  assert.deepEqual(off({ error: "engine busy" }, true), {
    allowed: false,
    reason: "The diff did not load: try again before deciding",
  });
  assert.deepEqual(off({ revision: 2, files: [] }, true), {
    allowed: false,
    reason: "This diff is of revision 2, not 3: refresh to review the current change",
  });
  assert.deepEqual(off(loaded, true), { allowed: true, reason: null });
});

test("gateFor knows where each layout shows a change's diff (#298)", () => {
  const item = { name: "foo", scope: "global", revision: 3 };
  const loaded = { revision: 3, files: [] };
  const gate = (where) => gateFor(item, loaded, where);
  assert.equal(gate({ layout: "narrow", open: true }).allowed, true);
  assert.equal(gate({ layout: "narrow", open: false }).reason, "Show the changes to review this revision first");
  assert.equal(gate({ layout: "wide", selected: true }).allowed, true);
  assert.equal(
    gate({ layout: "wide", selected: false, open: true }).reason,
    "Select this change to review this revision first",
    "wide: a card's diff is the pane's only while it is selected",
  );
  assert.equal(gate({ layout: "pane" }).allowed, true);
  assert.equal(gate({ layout: "inbox", open: true }).allowed, true);
  assert.equal(gate({ layout: "inbox", open: false }).reason, "Inspect the diff to review this revision first");
  assert.equal(gateFor(item, undefined, { layout: "pane" }).reason, "Loading the diff of this revision…");
  assert.throws(() => gate({ layout: "split" }), /layout/);
});

test("recheck sends a decision only if the change read again just now is still the revision shown (#298)", () => {
  const shown = { name: "foo", scope: "global", revision: 3 };
  assert.deepEqual(recheck(shown, { revision: 3, files: [] }), { send: true, note: null });
  assert.deepEqual(recheck(shown, { revision: 4, files: [] }), {
    send: false,
    note: "foo was replaced by revision 4: review it first",
  });
  assert.deepEqual(recheck(shown, { error: "engine busy" }), {
    send: false,
    note: "Could not check that revision 3 of foo still waits, so nothing was sent: engine busy",
  });
});

test("reloadingDiff shows a retried diff as loading again (#298)", () => {
  const key = "foo@global#3";
  const retrying = reloadingDiff({ [key]: { error: "engine busy" } }, key);
  assert.equal(needsDiff(retrying[key]), true);
  const gate = decisionGate({ revision: 3 }, retrying[key], { shown: true });
  assert.equal(gate.reason, "Loading the diff of this revision…");
  const none = {};
  assert.equal(reloadingDiff(none, key), none, "not cached: the same object");
});

test("storeDiff drops a diff that answers after its change left the list (#298)", () => {
  const listed = { name: "foo", scope: "global", revision: 3 };
  const removed = { ...listed, revision: 2 };
  const keys = new Set([pendingKey(listed)]);
  const diffs = {};
  const kept = storeDiff(diffs, keys, pendingKey(listed), { revision: 3, files: [] });
  assert.deepEqual(kept, { [pendingKey(listed)]: { revision: 3, files: [] } });
  assert.equal(storeDiff(kept, keys, pendingKey(removed), { revision: 2, files: [] }), kept, "late answer: not stored");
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

  // While the list is read again (Refresh, #298) no card may be decided: it may show a change already replaced.
  const reading = busyState(null, first, true);
  assert.equal(reading.isAnyBusy, true);
  assert.equal(reading.isItemBusy, false);
  assert.equal(reading.statusText, null);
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
