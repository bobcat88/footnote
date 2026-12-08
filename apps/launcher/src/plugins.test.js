import { describe, it } from "node:test";
import assert from "node:assert/strict";
import {
  STATUS,
  anyNeedsUpgrade,
  canInstall,
  consentSummary,
  formatBytes,
  formatVerified,
  isHttps,
  jobKind,
  pluginJob,
  pluginStatus,
  policyLabel,
  progressPercent,
  restartNeeded,
  upgradeSummary,
  verificationChecks,
  verifySummary,
} from "./plugins.js";
import { fixtures } from "./fixtures.js";

const row = (name) => fixtures[name]["plugins list"].plugins[0];

describe("plugin status (#388)", () => {
  it("names every fixture state with the right badge", () => {
    assert.equal(pluginStatus(row("ok")), "verified");
    assert.equal(pluginStatus(row("empty")), "none");
    assert.equal(pluginStatus(row("policy")), "blocked");
    assert.equal(pluginStatus(fixtures.policy["plugins list"].plugins[1]), "preapproved");
    assert.equal(pluginStatus(row("plugin_abi_mismatch")), "abi");
    assert.equal(pluginStatus(row("plugin_error")), "check");
    assert.equal(pluginStatus({ ...row("ok"), needs_upgrade: true }), "update");
    assert.equal(pluginStatus({ ...row("ok"), policy: { error: "bad json" } }), "blocked");
    for (const key of Object.keys(STATUS)) assert.ok(STATUS[key].label && STATUS[key].tone);
  });

  it("allows Install only for an uninstalled plugin no policy blocks", () => {
    assert.equal(canInstall(row("empty")), true);
    assert.equal(canInstall(row("ok")), false);
    assert.equal(canInstall(row("policy")), false);
    assert.equal(canInstall(fixtures.policy["plugins list"].plugins[1]), true);
  });

  it("words policies with their reason", () => {
    assert.equal(policyLabel({ action: "allow", reason: null }), null);
    assert.equal(policyLabel({ action: "forbid", reason: "no side downloads" }), "Blocked by your company: no side downloads");
    assert.equal(policyLabel({ action: "forbid", reason: null }), "Blocked by your company.");
    assert.equal(policyLabel({ action: "pre_approve", reason: " ok " }), "Pre-approved by your company: ok");
    assert.match(policyLabel({ error: "unknown action maybe" }), /cannot be read: unknown action maybe/);
  });
});

describe("plugin display", () => {
  it("formats sizes", () => {
    assert.equal(formatBytes(44_000_000), "44 MB");
    assert.equal(formatBytes(950_000), "950 KB");
    assert.equal(formatBytes(1_500_000_000), "1.5 GB");
    assert.equal(formatBytes(12), "12 B");
    assert.equal(formatBytes(null), "–");
  });

  it("formats the last verification time", () => {
    const now = Date.UTC(2026, 11, 8, 12, 0, 0);
    const s = now / 1000;
    assert.equal(formatVerified(null, now), "never");
    assert.equal(formatVerified(s - 5, now), "just now");
    assert.equal(formatVerified(s - 600, now), "10 min ago");
    assert.equal(formatVerified(s - 5 * 3600, now), "5 h ago");
    assert.equal(formatVerified(s - 3 * 86_400, now), "5 Dec 2026");
  });

  it("accepts only HTTPS sources", () => {
    assert.ok(isHttps("https://gitlab.com/johanproust/footnote/-/releases/v0.17.0"));
    assert.ok(!isHttps("http://example.com/x"));
    assert.ok(!isHttps("D:/offline/ggml-vulkan.dll"));
    assert.ok(!isHttps(null));
  });
});

describe("consent and upgrades", () => {
  it("summarises the offer with its exact verification", () => {
    const c = consentSummary(fixtures.empty["plugins install gpu-vulkan"]);
    assert.equal(c.id, "gpu-vulkan");
    assert.equal(c.size, "44 MB");
    assert.equal(c.reason, "Discrete GPU with Vulkan driver present");
    assert.ok(c.httpsSource);
    assert.deepEqual([c.checks.signature, c.checks.sha256, c.checks.pinned, c.checks.keyId], [true, true, true, "7c4e1a9b3f20d6e8"]);
    assert.equal(c.command, "footnote plugins install gpu-vulkan --yes");
    assert.equal(consentSummary(fixtures.empty["plugins install gpu-vulkan --yes"]), null);
    assert.equal(verificationChecks("").keyId, null);
  });

  it("lists pending upgrades and the restart a remove needs", () => {
    const u = upgradeSummary(fixtures.plugin_abi_mismatch["plugins upgrade"]);
    assert.equal(u.pending.length, 1);
    assert.equal(u.totalSize, "44 MB");
    assert.ok(u.needsConsent && !u.nothingToDo);
    assert.ok(upgradeSummary(fixtures.ok["plugins upgrade"]).nothingToDo);
    assert.ok(anyNeedsUpgrade(fixtures.plugin_abi_mismatch["plugins list"].plugins));
    assert.ok(!anyNeedsUpgrade(fixtures.ok["plugins list"].plugins));
    assert.ok(restartNeeded(fixtures.plugin_abi_mismatch["plugins remove gpu-vulkan"]));
    assert.ok(!restartNeeded(fixtures.ok["plugins remove gpu-vulkan"]));
  });

  it("finds the running download and its progress", () => {
    assert.equal(jobKind("gpu-vulkan"), "gpu.download");
    assert.equal(jobKind("pdf-ocr"), "plugins.pdf-ocr");
    const job = pluginJob(fixtures.plugin_downloading.jobs, "gpu-vulkan");
    assert.equal(progressPercent(job), 42);
    assert.equal(pluginJob(fixtures.ok.jobs, "gpu-vulkan"), null);
    assert.equal(progressPercent({ done: 5 }), null);
  });

  it("follows the job kind the engine names for a plugin", () => {
    const ocr = { id: "pdf-ocr", job_kind: "ocr.download" };
    assert.equal(jobKind(ocr), "ocr.download");
    assert.equal(jobKind({ id: "pdf-ocr", job_kind: "" }), "plugins.pdf-ocr");
    assert.equal(jobKind({ id: "gpu-vulkan" }), "gpu.download");
    const running = { kind: "ocr.download", state: "running", done: 3, total: 4 };
    const jobs = { jobs: [{ kind: "plugins.pdf-ocr", state: "running" }, running] };
    assert.equal(pluginJob(jobs, ocr), running);
    assert.equal(pluginJob(jobs, "pdf-ocr").kind, "plugins.pdf-ocr");
    assert.equal(pluginJob({ jobs: [{ ...running, state: "done" }] }, ocr), null);
  });

  it("summarises verification results", () => {
    assert.ok(verifySummary(fixtures.ok["plugins verify"]).ok);
    assert.ok(verifySummary(fixtures.ok["plugins verify gpu-vulkan"]).text.startsWith("gpu-vulkan verified"));
    const bad = verifySummary(fixtures.plugin_error["plugins verify"]);
    assert.equal(bad.ok, false);
    assert.match(bad.text, /SHA-256 no longer matches/);
    assert.match(verifySummary({ verified: true, plugins: [] }).text, /nothing to verify/);
  });
});
