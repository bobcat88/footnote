import { test } from "node:test";
import assert from "node:assert/strict";
import { gpuView, runningWorkers } from "./gpu.js";

test("gpuView hides toggle when no discrete GPU is detected", () => {
  const v = gpuView({ embedding_device: { discrete_gpu: false, vulkan_driver: false } }, [], []);
  assert.equal(v.discrete, false);
  assert.equal(v.canToggle, false);
  assert.equal(v.activeLabel, null);
});

test("gpuView reports discrete GPU off, missing driver, downloading, and active states", () => {
  const off = gpuView(
    {
      embedding_device: {
        discrete_gpu: true,
        gpu_name: "AMD Radeon RX 6800",
        vulkan_driver: true,
        addon_installed: false,
        gpu_module_built: true,
        enabled: false,
      },
    },
    [{ key: "library.embed_gpu", value: false, locked: false }],
    [],
  );
  assert.equal(off.discrete, true);
  assert.equal(off.enabled, false);
  assert.equal(off.canToggle, true);
  assert.equal(off.activeLabel, null);

  const missingDriver = gpuView(
    {
      embedding_device: {
        discrete_gpu: true,
        gpu_name: "AMD Radeon RX 6800",
        vulkan_driver: false,
        addon_installed: false,
        enabled: false,
        detail: "no Vulkan driver (vulkan-1.dll) found",
      },
    },
    [],
    [],
  );
  assert.equal(missingDriver.discrete, true);
  assert.equal(missingDriver.vulkanDriver, false);
  assert.equal(missingDriver.canToggle, false);

  const downloading = gpuView(
    {
      embedding_device: {
        discrete_gpu: true,
        gpu_name: "AMD Radeon RX 6800",
        vulkan_driver: true,
        addon_installed: false,
        enabled: false,
      },
    },
    [],
    [{ kind: "gpu.download", label: "ggml-vulkan.dll", state: "running", done: 18_400_000, total: 42_500_000 }],
  );
  assert.equal(downloading.activeJob.done, 18_400_000);

  const active = gpuView(
    {
      embedding_device: {
        discrete_gpu: true,
        gpu_name: "AMD Radeon RX 6800",
        vulkan_driver: true,
        addon_installed: true,
        enabled: true,
        last_run: "GPU AMD Radeon RX 6800 (Vulkan)",
      },
    },
    [{ key: "library.embed_gpu", value: true, locked: false }],
    [],
  );
  assert.equal(active.enabled, true);
  assert.equal(active.activeLabel, "GPU AMD Radeon RX 6800 (Vulkan)");
});

test("gpuView blocks toggling when locked by company policy", () => {
  const locked = gpuView(
    {
      embedding_device: {
        discrete_gpu: true,
        gpu_name: "AMD Radeon RX 6800",
        vulkan_driver: true,
        addon_installed: false,
        enabled: false,
      },
    },
    [{ key: "library.embed_gpu", value: false, locked: true, reason: "managed laptops keep GPU free" }],
    [],
  );
  assert.equal(locked.locked, true);
  assert.equal(locked.canToggle, false);
  assert.equal(locked.policyReason, "managed laptops keep GPU free");
});

test("runningWorkers tells silent restart apart from confirmed restart", () => {
  assert.equal(runningWorkers({ products: { memory: { daemon_running: false } }, embedding_device: { workers_running: false } }, []).any, false);

  const daemonOnly = runningWorkers({ products: { memory: { daemon_running: true } } }, []);
  assert.equal(daemonOnly.any, true);
  assert.match(daemonOnly.reason, /Memory daemon/);

  const both = runningWorkers(
    { products: { memory: { daemon_running: true } } },
    [{ kind: "docs.embed", state: "running" }],
  );
  assert.equal(both.any, true);
  assert.match(both.reason, /Memory daemon and a background embedding worker/);
});
