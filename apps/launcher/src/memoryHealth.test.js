// npm test
import { test } from "node:test";
import assert from "node:assert/strict";
import {
  FIELDS,
  HANDOFF_KEY,
  LAST_ARGS,
  RUN_ARGS,
  countsText,
  describeLast,
  lifetimeLabel,
  optionValue,
  parseTtl,
  rangeHint,
  rangeOf,
  relativeTime,
  runSummary,
} from "./memoryHealth.js";
import { classifyCommand } from "./data.js";

const [handoff, session] = FIELDS;

test("parseTtl accepts whole numbers inside the range and explains everything else", () => {
  assert.deepEqual(parseTtl("48", handoff.range, "hours"), { ok: true, value: 48 });
  assert.deepEqual(parseTtl(" 1 ", handoff.range, "hours"), { ok: true, value: 1 });
  assert.deepEqual(parseTtl("8760", handoff.range, "hours"), { ok: true, value: 8760 });
  for (const bad of ["", "  ", "0", "8761", "-3", "2.5", "1e3", "two", null, undefined]) {
    const r = parseTtl(bad, handoff.range, "hours");
    assert.equal(r.ok, false, String(bad));
    assert.match(r.error, /hours/);
  }
  assert.match(parseTtl("366", session.range, "days").error, /1 to 365 days/);
});

test("the engine's range wins over the built-in one", () => {
  assert.deepEqual(rangeOf(handoff, { range: [2, 100] }), [2, 100]);
  assert.deepEqual(rangeOf(handoff, { range: null }), [1, 8760]);
  assert.deepEqual(rangeOf(session, undefined), [1, 365]);
  assert.deepEqual(rangeOf(session, { range: [1.5, 3] }), [1, 365]);
});

test("optionValue uses the saved number and falls back to the default", () => {
  assert.equal(optionValue(handoff, { value: 72 }), 72);
  assert.equal(optionValue(handoff, undefined), 48);
  assert.equal(optionValue(session, { value: "x" }), 14);
});

test("lifetimeLabel names hours, with days when they are whole", () => {
  assert.equal(lifetimeLabel(1, "hours"), "1 hour");
  assert.equal(lifetimeLabel(36, "hours"), "36 hours");
  assert.equal(lifetimeLabel(48, "hours"), "48 hours (2 days)");
  assert.equal(lifetimeLabel(49, "hours"), "49 hours");
  assert.equal(lifetimeLabel(1, "days"), "1 day");
  assert.equal(lifetimeLabel(14, "days"), "14 days");
});

test("relativeTime counts in the largest sensible unit", () => {
  const now = 1_800_000_000_000;
  const s = now / 1000;
  assert.equal(relativeTime(s - 10, now), "just now");
  assert.equal(relativeTime(s + 500, now), "just now");
  assert.equal(relativeTime(s - 60, now), "1 minute ago");
  assert.equal(relativeTime(s - 3 * 3600, now), "3 hours ago");
  assert.equal(relativeTime(s - 47 * 3600, now), "47 hours ago");
  assert.equal(relativeTime(s - 5 * 86400, now), "5 days ago");
});

test("countsText and runSummary read as sentences", () => {
  assert.equal(countsText(0, 0), "nothing");
  assert.equal(countsText(1, 0), "1 handoff");
  assert.equal(countsText(2, 1), "2 handoffs and 1 session note");
  assert.equal(countsText(0, 1200), "1,200 session notes");
  assert.equal(runSummary({ handoffs: 0, sessions: 0 }), "Memory check done: nothing was past its lifetime.");
  assert.equal(runSummary({ handoffs: 1, sessions: 4 }), "Memory check done: retired 1 handoff and 4 session notes.");
  assert.equal(runSummary(undefined), "Memory check done: nothing was past its lifetime.");
});

test("describeLast covers never, ok, nothing retired and a failed run", () => {
  const now = 1_800_000_000_000;
  const at = now / 1000 - 3 * 3600;
  assert.equal(describeLast(null, now).state, "never");
  assert.equal(describeLast(undefined, now).state, "never");
  assert.equal(describeLast("junk", now).state, "never");
  const ok = describeLast({ ran_at: at, handoffs: 1, sessions: 4, error: null }, now);
  assert.deepEqual([ok.state, ok.text], ["ok", "Checked 3 hours ago: retired 1 handoff and 4 session notes"]);
  assert.match(ok.detail, /memory-restore/);
  const none = describeLast({ ran_at: at, handoffs: 0, sessions: 0 }, now);
  assert.equal(none.text, "Checked 3 hours ago: retired nothing");
  assert.equal(none.detail, "Nothing was past its lifetime.");
  const bad = describeLast({ ran_at: at, error: "database is locked" }, now);
  assert.deepEqual([bad.state, bad.text, bad.detail], ["error", "Last check failed 3 hours ago", "database is locked"]);
  assert.equal(describeLast({ error: "x" }, now).text, "Last check failed");
});

test("the launcher reads the last run as a cached read and Run now as a write that refreshes it", () => {
  assert.deepEqual(classifyCommand(LAST_ARGS), { kind: "read", domain: "memory-health" });
  const run = classifyCommand(RUN_ARGS);
  assert.equal(run.kind, "mutation");
  assert.ok(run.domains.includes("memory-health") && run.domains.includes("memory") && run.domains.includes("status"));
  const set = classifyCommand(["config", "set", HANDOFF_KEY, "72"]);
  assert.equal(set.kind, "mutation");
  assert.ok(set.domains.includes("options"));
});

test("rangeHint shows the range, and whole days for hours", () => {
  assert.equal(rangeHint(48, "hours", handoff.range), "1 to 8760 hours · 2 days");
  assert.equal(rangeHint(36, "hours", handoff.range), "1 to 8760 hours");
  assert.equal(rangeHint(14, "days", session.range), "1 to 365 days");
});
