// Pure state helpers for the opt-in GPU embedding add-on in Library (#677).

/** Derive the GPU embedding card's display state from `status`, `options`, and `jobs`. */
export function gpuView(status, options, jobs) {
  const ed = status?.embedding_device ?? null;
  const opt = (options ?? []).find((o) => o.key === "library.embed_gpu") ?? null;
  const discrete = Boolean(ed?.discrete_gpu);
  const gpuName = ed?.gpu_name ?? null;
  const vulkanDriver = Boolean(ed?.vulkan_driver);
  const gpuModuleBuilt = ed?.gpu_module_built !== false;
  const addonInstalled = Boolean(ed?.addon_installed);
  const enabled = Boolean(ed?.enabled ?? (addonInstalled && opt?.value === true));
  const locked = Boolean(opt?.locked);
  const policyReason = opt?.reason ?? null;
  const activeJob = (jobs ?? []).find((j) => j.kind === "gpu.download" && j.state === "running") ?? null;

  let activeLabel = null;
  if (enabled) {
    if (typeof ed?.last_run === "string" && ed.last_run.startsWith("GPU ")) {
      activeLabel = ed.last_run;
    } else {
      activeLabel = "Vulkan ready";
    }
  }

  return {
    discrete,
    gpuName,
    vulkanDriver,
    gpuModuleBuilt,
    addonInstalled,
    enabled,
    locked,
    policyReason,
    activeJob,
    activeLabel,
    detail: ed?.detail ?? null,
    canToggle: discrete && vulkanDriver && gpuModuleBuilt && !locked,
  };
}

/** Whether a Footnote daemon or background worker is running, and why a restart needs confirmation. */
export function runningWorkers(status, jobs) {
  const daemon = Boolean(status?.products?.memory?.daemon_running);
  const embedding = (jobs ?? []).some(
    (j) => j.state === "running" && (j.kind === "docs.embed" || j.kind === "hook.embed"),
  );
  const workersFlag = Boolean(status?.embedding_device?.workers_running);
  const any = daemon || embedding || workersFlag;

  let reason = "";
  if (daemon && embedding) {
    reason = "The Memory daemon and a background embedding worker are running.";
  } else if (embedding) {
    reason = "A background embedding worker is running.";
  } else if (daemon) {
    reason = "The Memory daemon is running.";
  } else if (workersFlag) {
    reason = "A background Footnote worker is running.";
  }

  return { any, daemon, embedding, reason };
}
