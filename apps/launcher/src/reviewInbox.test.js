import { describe, it } from "node:test";
import assert from "node:assert/strict";
import { latestOnly } from "./data.js";
import { INBOX_TABS, buildReviewInbox, loadInboxOnce, resolveInboxTab } from "./reviewInbox.js";

describe("resolveInboxTab", () => {
  it("normalizes aliases and falls back to all", () => {
    assert.ok(INBOX_TABS.includes("autoDocs"));
    assert.equal(resolveInboxTab(undefined), "all");
    assert.equal(resolveInboxTab("memory"), "memories");
    assert.equal(resolveInboxTab("skill"), "skills");
    assert.equal(resolveInboxTab("auto-docs"), "autoDocs");
    assert.equal(resolveInboxTab("docs"), "autoDocs");
    assert.equal(resolveInboxTab("corpora"), "index");
    assert.equal(resolveInboxTab("health"), "index");
    assert.equal(resolveInboxTab("unknown"), "all");
  });
});

describe("buildReviewInbox", () => {
  it("combines memories, skills, auto-docs prompts, untrusted hooks, and index health", () => {
    const model = buildReviewInbox({
      review: {
        pending: [{ id: 88, kind: "decision", text: "Use SWR cache" }],
        skills_pending: [
          {
            name: "css-transitions",
            scope: "global",
            revision: 3,
            kind: "edit",
            agent: "Claude",
            changed: ["SKILL.md", "scripts/check.mjs"],
          },
        ],
      },
      autoDocs: {
        enabled: true,
        crawler_enabled: true,
        projects: [
          {
            name: "harbor-web",
            root: "D:/src/harbor-web",
            consent: "pending",
            libraries: ["vite", "lucide-react"],
            hosts: ["github.com"],
          },
          {
            name: "quarantined-proj",
            root: "D:/src/quarantined-proj",
            consent: "yes",
            last_run: { quarantined: 2 },
          },
        ],
      },
      options: {
        options: [
          { key: "memory.skill_rewrite", value: true, locked: false },
          { key: "memory.skills", value: true, locked: false },
          { key: "library.auto_docs", value: true, locked: false },
          { key: "library.crawler_enabled", value: true, locked: false },
        ],
      },
      corpora: {
        corpora: [
          { path: "D:/docs/missing", exists: false },
          { path: "D:/docs/unreadable", exists: null },
          { path: "D:/docs/ok", exists: true },
        ],
      },
      docs: { docs: [] },
      projects: {
        projects: [{ name: "harbor-web", root: "D:/src/harbor-web", exists: true, code_graph: false }],
      },
      status: {
        products: {
          code: { built: true, enabled: true },
          memory: {
            agents: [{ name: "Claude", hooks: true, hooks_untrusted: true }],
            clean: { stale_anchors_last_run: 3 },
          },
        },
      },
      skillsList: {
        themes: [{ theme: "agents", skills: 4 }],
        detected: [],
      },
    });

    assert.equal(model.counts.total, 5);
    assert.equal(model.memories.length, 1);
    assert.equal(model.memories[0].id, 88);
    assert.equal(model.skills.length, 1);
    assert.equal(model.skills[0].key, "css-transitions@global#3");
    assert.equal(model.untrustedAgents.length, 1);
    assert.equal(model.skillPrereq.needsSetup, false);
    assert.equal(model.autoPrompts.length, 1);
    assert.equal(model.autoPrompts[0].canApprove, true);
    assert.equal(model.quarantined.count, 2);
    assert.equal(model.missingCorpora.length, 1);
    assert.equal(model.unreadableCorpora.length, 1);
    assert.equal(model.missingCodeGraphs.length, 1);
    assert.equal(model.staleAnchorsLastRun, 3);
  });

  it("gives projects without a code graph a root taken from the engine's `path`", () => {
    const model = buildReviewInbox({
      projects: { projects: [{ name: "wefton", path: "D:/Projets/wefton", exists: true, code_graph: false }] },
    });
    assert.deepEqual(model.missingCodeGraphs.map((p) => p.root), ["D:/Projets/wefton"]);
  });

  it("disables auto-docs approvals when org locks auto_docs off", () => {
    const model = buildReviewInbox({
      autoDocs: {
        projects: [{ name: "demo", root: "D:/src/demo", consent: "pending", libraries: ["react"] }],
      },
      options: {
        options: [
          { key: "library.auto_docs", value: false, locked: true },
          { key: "library.crawler_enabled", value: true, locked: false },
        ],
      },
    });

    assert.equal(model.autoEnabled, false);
    assert.equal(model.autoLocked, true);
    assert.equal(model.autoOffReason, "Auto-fetch is disabled by your company policy.");
    assert.equal(model.autoPrompts[0].canApprove, false);
  });
});

describe("loadInboxOnce", () => {
  // Two overlapping loads, as a Refresh during another load: each answers memory-review from its own deferred, and only
  // the latest may write the list and end the refresh (#298).
  function inbox() {
    const startRead = latestOnly();
    const state = { review: null, refreshing: false };
    const load = (answer) => {
      state.refreshing = true;
      return loadInboxOnce({
        run: (cmd) => (cmd === "memory-review" ? answer.promise : Promise.resolve(null)),
        isLatest: startRead(),
        write: (raw) => (state.review = raw.review),
        done: () => (state.refreshing = false),
      });
    };
    return { state, load };
  }
  const later = () => {
    let resolve;
    let reject;
    const promise = new Promise((res, rej) => ((resolve = res), (reject = rej)));
    return { promise, resolve, reject };
  };

  it("keeps an older load that ends last from writing its list or ending the refresh (#298)", async () => {
    const { state, load } = inbox();
    const [older, newer] = [later(), later()];
    const first = load(older);
    const second = load(newer);
    newer.resolve("revision 3");
    await second;
    assert.deepEqual(state, { review: "revision 3", refreshing: false });
    older.resolve("revision 2");
    await first;
    assert.deepEqual(state, { review: "revision 3", refreshing: false });
  });

  it("keeps an older load that ends first from ending the newer refresh, so decisions wait (#298)", async () => {
    const { state, load } = inbox();
    const [older, newer] = [later(), later()];
    const first = load(older);
    const second = load(newer);
    older.resolve("revision 2");
    await first;
    assert.deepEqual(state, { review: null, refreshing: true });
    newer.resolve("revision 3");
    await second;
    assert.deepEqual(state, { review: "revision 3", refreshing: false });
  });

  it("reads a failed answer as null and still ends the load", async () => {
    const { state, load } = inbox();
    const failing = later();
    const done = load(failing);
    failing.reject("ENGINE_MISSING");
    await done;
    assert.deepEqual(state, { review: null, refreshing: false });
  });
});
