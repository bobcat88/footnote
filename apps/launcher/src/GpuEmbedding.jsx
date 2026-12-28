import { useEffect, useRef, useState } from "react";
import { cancelInstall, footnote, footnoteFresh, mb, pollVisible, restartApp } from "./data.js";
import { gpuView, runningWorkers } from "./gpu.js";
import { Switch, toast } from "./ui.jsx";

export function GpuEmbedding({
  status, options, jobs, onChanged, poll = pollVisible,
  run = footnote, runFresh = footnoteFresh, restart = restartApp, cancel = cancelInstall,
}) {
  const view = gpuView(status, options, jobs);
  const [pendingToggle, setPendingToggle] = useState(null);
  const busy = pendingToggle !== null;
  const cancelling = useRef(false);
  const skipAutoRestart = useRef(false);
  const toggleToken = useRef(0);
  const [progress, setProgress] = useState(null);
  const [error, setError] = useState(null);
  const [restartAsk, setRestartAsk] = useState(null); // { next: boolean, reason: string } | null
  const [restarting, setRestarting] = useState(false);
  const toggleRef = useRef(null);

  const externalRunning = Boolean(view.activeJob);
  const downloading = pendingToggle === true || externalRunning;
  const liveProgress = progress ?? (view.activeJob ? { done: view.activeJob.done, total: view.activeJob.total } : null);

  useEffect(() => {
    if (!downloading && progress !== null) setProgress(null);
  }, [downloading, progress]);

  useEffect(() => {
    if (!downloading) return;
    let active = true;
    const stop = poll(
      () =>
        run("jobs").then((j) => {
          if (!active) return;
          const job = (j?.jobs ?? []).find((x) => x.kind === "gpu.download" && x.state === "running");
          if (job) setProgress({ done: job.done, total: job.total });
        }, () => {}),
      400,
      { nativeVisible: true },
    );
    return () => {
      active = false;
      stop();
    };
  }, [downloading, poll, run]);

  if (!view.discrete) return null;

  const finishRestart = async (next) => {
    const [latestStatus, latestJobs] = await Promise.all([
      runFresh("status").catch(() => status),
      run("jobs").catch(() => ({ jobs })),
    ]);
    const workers = runningWorkers(latestStatus, latestJobs?.jobs ?? jobs);
    if (!workers.any) {
      setRestarting(true);
      try {
        await restart();
        toast(next ? "GPU embedding enabled." : "Switched document embedding back to the CPU.");
      } catch (e) {
        setError(String(e));
        setRestartAsk({ next, reason: "" }); // the setting is saved: only the restart is left to retry
      } finally {
        setRestarting(false);
        onChanged?.();
      }
      return;
    }
    setRestartAsk({ next, reason: workers.reason });
  };

  const onToggle = async (next) => {
    if (!view.canToggle || busy || restarting) return;
    const token = ++toggleToken.current;
    setError(null);
    cancelling.current = false;
    skipAutoRestart.current = false;
    setProgress(null);
    setRestartAsk(null);
    setPendingToggle(next);
    try {
      await run("gpu", next ? "enable" : "disable");
      if (skipAutoRestart.current) {
        setRestartAsk({ next, reason: "The download finished before it could be cancelled." });
        onChanged?.();
        return;
      }
      await finishRestart(next);
    } catch (e) {
      if (!cancelling.current) {
        const message = String(e);
        setError(message.includes("does not match the release checksum")
          ? "The downloaded GPU add-on failed verification. Try downloading it again."
          : message);
      }
      onChanged?.();
    } finally {
      if (toggleToken.current === token) {
        setPendingToggle(null);
        setProgress(null);
      }
    }
  };

  const cancelDownload = async () => {
    const token = toggleToken.current;
    cancelling.current = true;
    skipAutoRestart.current = true;
    const ok = await cancel().catch((e) => {
      if (toggleToken.current === token) setError(String(e));
      return false;
    });
    if (toggleToken.current !== token) return;
    if (!ok) {
      cancelling.current = false;
      onChanged?.();
    }
  };

  const dismissRestart = () => {
    setRestartAsk(null);
    setError(null); // a failed restart must not leave a "Try again" that flips the setting
    onChanged?.();
    requestAnimationFrame(() => toggleRef.current?.focus());
  };

  const doRestart = async () => {
    setRestarting(true);
    setError(null);
    try {
      await restart();
      setRestartAsk(null);
      toast(restartAsk?.next ? "Restarted with GPU embedding." : "Restarted with CPU embedding.");
      onChanged?.();
    } catch (e) {
      setError(String(e));
    } finally {
      setRestarting(false);
    }
  };

  const dlPct = liveProgress?.total ? Math.min(100, Math.round((100 * (liveProgress.done ?? 0)) / liveProgress.total)) : null;

  return (
    <section className="card setting sq lit gpu-setting" aria-labelledby="gpu-embed-title">
      <div className="title">
        <h2 id="gpu-embed-title">Embed documents on the GPU</h2>
        {view.locked ? (
          <span className="locked">
            <svg aria-hidden="true" width="12" height="12" viewBox="0 0 12 12">
              <rect x="2" y="5.5" width="8" height="5.5" rx="1.5" fill="currentColor" />
              <path d="M4 5.5V4a2 2 0 0 1 4 0v1.5" fill="none" stroke="currentColor" strokeWidth="1.3" />
            </svg>
            {view.enabled ? "On" : "Off"}, set by your company
          </span>
        ) : (
          <span className="toggle">
            {view.activeLabel && !restartAsk && <span className="state-dot">{view.activeLabel}</span>}
            <span aria-hidden="true">
              {downloading ? "Downloading" : restartAsk ? "Restart required" : !view.canToggle ? "Unavailable" : view.enabled ? "On" : "Off"}
            </span>
            <Switch
              innerRef={toggleRef}
              checked={restartAsk?.next ?? view.enabled}
              labelledBy="gpu-embed-title"
              disabled={!view.canToggle || busy || downloading || restarting || Boolean(restartAsk)}
              onChange={onToggle}
            />
          </span>
        )}
      </div>

      {view.locked && view.policyReason && (
        <p className="policy"><strong>Your company’s policy:</strong> {view.policyReason}</p>
      )}

      <p className="copy">
        When enabled, Footnote uses <strong>{view.gpuName}</strong> to embed Library documents in bulk and downloads{" "}
        <code className="mono">ggml-vulkan.dll</code> with SHA-256 verification.
      </p>
      <p className="copy cost">
        <strong>Warning.</strong> The GPU is shared with games and video while a Library embeds; queries stay on the CPU.
      </p>

      {!view.vulkanDriver && (
        <p className="policy" role="status">
          <strong>Vulkan driver needed.</strong>{" "}
          {view.detail || "No Vulkan driver (vulkan-1.dll) was found. Install your GPU vendor's graphics driver to enable GPU embedding — no Vulkan SDK is needed."}
        </p>
      )}

      {view.vulkanDriver && !view.gpuModuleBuilt && (
        <p className="policy" role="status">
          <strong>Release build needed.</strong> This build cannot load GPU backend modules; install a release build to use GPU embedding.
        </p>
      )}

      {downloading && (
        <div className="gpu-progress" role="status" aria-live="polite">
          <span className="shimmer">
            Downloading and verifying <code className="mono">ggml-vulkan.dll</code>
            {dlPct != null ? ` · ${dlPct} %` : "…"}
          </span>
          <progress max={100} value={dlPct ?? undefined} aria-label="Downloading and verifying ggml-vulkan.dll" />
          <span className="mono dimmed small">
            {liveProgress?.done != null && liveProgress?.total
              ? `${mb(liveProgress.done)} / ${mb(liveProgress.total)}`
              : "Preparing download…"}
          </span>
          {busy && (
            <button type="button" className="btn" onClick={cancelDownload}>Cancel</button>
          )}
        </div>
      )}

      {restartAsk && (
        <div
          className="confirm"
          role="group"
          aria-labelledby="gpu-restart-title"
          aria-describedby="gpu-restart-desc"
          onKeyDown={(e) => e.key === "Escape" && dismissRestart()}
        >
          <p id="gpu-restart-title">
            <strong>{restartAsk.next ? "Restart Footnote to use the GPU?" : "Restart Footnote to resume on the CPU?"}</strong>
          </p>
          <p id="gpu-restart-desc">
            {restartAsk.reason} Restarting stops current background work and reopens Footnote.
          </p>
          <div className="actions">
            <button type="button" className="btn primary" disabled={restarting} onClick={doRestart}>
              {restarting ? "Restarting…" : "Restart now"}
            </button>
            <button type="button" className="btn" disabled={restarting} onClick={dismissRestart} autoFocus>
              Later
            </button>
          </div>
        </div>
      )}

      {error && (
        <p className="copy warn" role="alert">
          {error}{" "}
          {view.canToggle && !downloading && !restartAsk && (
            <button type="button" className="btn" onClick={() => onToggle(!view.enabled)}>Try again</button>
          )}
        </p>
      )}
    </section>
  );
}

/** Library card for the opt-in GPU document-embedding add-on (#677). */
export default GpuEmbedding;
