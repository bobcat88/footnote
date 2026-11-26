import { describe, it } from "node:test";
import assert from "node:assert/strict";
import {
  autoDocsConsentLabel,
  formatLibList,
  passiveDocJobs,
  pendingAutoDocs,
  promptTitle,
} from "./autoDocs.js";

describe("autoDocs helpers", () => {
  it("returns only pending projects with libraries when enabled", () => {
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
    assert.deepEqual(pendingAutoDocs({ ...data, enabled: false }), []);
    assert.deepEqual(pendingAutoDocs(data, false), []);
    assert.deepEqual(pendingAutoDocs({ ...data, crawler_enabled: false }), []);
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
  });
});
