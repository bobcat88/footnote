// npm test
import { test } from "node:test";
import assert from "node:assert/strict";
import {
  SPLIT_MIN_WIDTH,
  busyState,
  formatAgent,
  formatProvenance,
  pendingKey,
  resolveSelectedKey,
  shortSession,
  shouldUseSplitLayout,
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
