import { describe, it } from "node:test";
import assert from "node:assert/strict";
import {
  autoDocsConsentLabel,
  autoDocsOffReason,
  canApprovePending,
  formatLibList,
  passiveDocJobs,
  pendingAutoDocs,
  promptTitle,
  quarantinedCount,
  quarantinedSummary,
} from "./autoDocs.js";

describe("autoDocs helpers", () => {
  it("returns pending projects with libraries when crawler is enabled, even if auto_docs is off", () => {
    const data = {
      enabled: true,
      projects: [
        { name: "a", consent: "pending", libraries: [{ name: "serde" }] },
        { name: "b", consent: "yes", libraries: [{ name: "tokio" }] },
        { name: "c", consent: "no", libraries: [{ name: "clap" }] },
        { name: "d", consent: "pending", libraries: [] },
      ],
    };
    assert.deepEqual(
      pendingAutoDocs(data).map((p) => p.name),
      ["a"],
    );
    assert.deepEqual(
      pendingAutoDocs({ ...data, enabled: false }).map((p) => p.name),
      ["a"],
    );
    assert.deepEqual(pendingAutoDocs(data, false), []);
    assert.deepEqual(pendingAutoDocs({ ...data, crawler_enabled: false }), []);
  });

  it("computes approval eligibility and off-state explanation", () => {
    assert.equal(canApprovePending({ autoEnabled: true, autoLocked: false, crawlerEnabled: true }), true);
    assert.equal(canApprovePending({ autoEnabled: false, autoLocked: false, crawlerEnabled: true }), true);
    assert.equal(canApprovePending({ autoEnabled: false, autoLocked: true, crawlerEnabled: true }), false);
    assert.equal(canApprovePending({ autoEnabled: true, autoLocked: false, crawlerEnabled: false }), false);
    assert.equal(autoDocsOffReason(true, false), "");
    assert.match(autoDocsOffReason(false, false), /currently off/i);
    assert.match(autoDocsOffReason(false, true), /company policy/i);
  });

  it("summarizes quarantined counts across doc entries and project runs", () => {
    assert.equal(quarantinedCount({ quarantined: 2 }), 2);
    assert.equal(quarantinedCount({ quarantined_pages: [{ url: "https://x/1" }] }), 1);
    assert.equal(quarantinedCount({}), 0);

    const summary = quarantinedSummary([
      {
        name: "alpha",
        last_run: {
          quarantined: 2,
          ingested: [{ site: "serde", library: "serde", quarantined: 2 }],
        },
      },
      { name: "beta", last_run: { quarantined: 1 } },
      { name: "gamma", last_run: { quarantined: 0, ingested: [] } },
    ]);
    assert.equal(summary.count, 3);
    assert.deepEqual(summary.sites, ["serde", "beta"]);
  });

  it("filters running docs.crawl and docs.embed jobs", () => {
    const jobs = [
      { id: "1", kind: "docs.crawl", state: "running", label: "serde" },
      { id: "2", kind: "docs.embed", state: "running", label: "tokio" },
      { id: "3", kind: "docs.crawl", state: "done", label: "old" },
      { id: "4", kind: "gpu.download", state: "running", label: "ggml-vulkan.dll" },
    ];
    assert.deepEqual(
      passiveDocJobs(jobs).map((j) => j.id),
      ["1", "2"],
    );
  });

  it("formats consent labels, library lists, and prompt titles", () => {
    assert.equal(autoDocsConsentLabel("yes"), "Auto-fetch on");
    assert.equal(autoDocsConsentLabel("no"), "Skipped");
    assert.equal(autoDocsConsentLabel("pending"), "Needs answer");

    assert.equal(promptTitle({ libraries: [{ name: "serde" }] }), "Fetch docs for 1 library?");
    assert.equal(
      promptTitle({ libraries: Array.from({ length: 14 }, (_, i) => ({ name: `p${i}` })) }),
      "Fetch docs for 14 libraries?",
    );

    const libs = Array.from({ length: 8 }, (_, i) => ({ name: `lib${i}`, version: i === 0 ? "1.0" : null }));
    assert.equal(formatLibList(libs, 3), "lib0@1.0, lib1, lib2 +5 more");
    assert.equal(formatLibList(["vite", "lucide-react"], 6), "vite, lucide-react");
    assert.equal(formatLibList(["vite", { name: "axum", version: "0.8" }, null, ""], 6), "vite, axum@0.8");
  });
});
