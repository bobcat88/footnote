import "./plugins.css";
import { useCallback, useEffect, useRef, useState } from "react";
import { Lock, ShieldCheck } from "lucide-react";
import { cancelInstall, footnote, pollVisible } from "./data.js";
import { InstallPluginFile } from "./InstallPluginFile.jsx";
import {
  STATUS,
  anyNeedsUpgrade,
  canInstall,
  consentSummary,
  formatBytes,
  formatVerified,
  isHttps,
  pluginJob,
  pluginStatus,
  policyLabel,
  progressPercent,
  restartNeeded,
  upgradeSummary,
  verifySummary,
} from "./plugins.js";

// The Plugins screen (#388): optional engine add-ons fetched apart from the engine. Nothing is downloaded until the person
// confirms the engine's own offer (`plugins install <id>` without `--yes` makes no request); each file is checked against a
// pinned Ed25519 release key and its SHA-256 before it is placed, and again before each use.

const UPGRADE = "*upgrade";

export default function Plugins({
  exec = footnote,
  cancel = cancelInstall,
  poll = pollVisible,
  listFolders,
} = {}) {
  const [round, setRound] = useState(0);
  const [state, setState] = useState({ loading: true });
  const [jobs, setJobs] = useState([]);
  const [busy, setBusy] = useState(null); // { id, action }: one engine call from this screen at a time
  const [panel, setPanel] = useState(null); // { id, type: "consent" | "remove" | "verify" | "error", data }
  const [download, setDownload] = useState(null); // { id } while a consented download runs (`UPGRADE` for upgrades)
  const [cancelled, setCancelled] = useState(() => new Set()); // downloads cancelled here, hidden until their job ends
  const [upgrade, setUpgrade] = useState(null); // `upgradeSummary` of the offer, or { error }
  const [restart, setRestart] = useState(null); // { id, name } when a removal waits for the workers to restart
  const [header, setHeader] = useState(null); // Verify all result: { ok, text }
  const [live, setLive] = useState(""); // what the screen reader hears
  const downloadTokenRef = useRef(0); // monotonic token isolating each consented download/upgrade from cancelled ones
  const returnFocusRef = useRef(null);
  const prevModalOpenRef = useRef(false);

  const captureFocus = () => {
    if (document.activeElement instanceof HTMLElement) returnFocusRef.current = document.activeElement;
  };
  const modalOpen = panel?.type === "consent" || panel?.type === "remove" || Boolean(upgrade) || Boolean(restart);
  useEffect(() => {
    if (prevModalOpenRef.current && !modalOpen) {
      const el = returnFocusRef.current;
      returnFocusRef.current = null;
      if (el && el.isConnected && !el.disabled) el.focus();
    }
    prevModalOpenRef.current = modalOpen;
  }, [modalOpen]);

  const reload = useCallback(() => setRound((r) => r + 1), []);

  useEffect(() => {
    let alive = true;
    Promise.all([exec("plugins", "list"), exec("jobs").catch(() => ({ jobs: [] }))]).then(
      ([list, j]) => {
        if (!alive) return;
        setState({ data: list });
        setJobs(j?.jobs ?? []);
      },
      (error) => alive && setState({ error: String(error) }),
    );
    return () => { alive = false; };
  }, [round]);

  const plugins = state.data?.plugins ?? [];
  const externalJob = plugins.some((p) => pluginJob(jobs, p) && !cancelled.has(p.id));
  const polling = Boolean(download) || externalJob;

  useEffect(() => {
    if (!plugins.length) return;
    setPanel((cur) => {
      if (!cur) return cur;
      const p = plugins.find((x) => x.id === cur.id);
      if (!p) return null;
      if (cur.type === "consent" && p.installed) return null;
      if (cur.type === "remove" && !p.installed) return null;
      return cur;
    });
    setCancelled((prev) => {
      if (prev.size === 0) return prev;
      let changed = false;
      const next = new Set();
      for (const id of prev) {
        const p = plugins.find((x) => x.id === id);
        if (p && pluginJob(jobs, p)) next.add(id);
        else changed = true;
      }
      return changed ? next : prev;
    });
  }, [plugins, jobs]);

  // A download answers only when it ends: its bytes come from the engine's job list meanwhile.
  useEffect(() => {
    if (!polling) return;
    let alive = true;
    const stop = poll(() => exec("jobs").then((j) => alive && setJobs(j?.jobs ?? []), () => {}), 500, { nativeVisible: true });
    return () => {
      alive = false;
      stop();
    };
  }, [polling]);

  const say = (text) => setLive(text);
  const run = async (id, action, fn) => {
    setBusy({ id, action });
    try {
      return await fn();
    } finally {
      setBusy(null);
    }
  };

  const askInstall = (p) => {
    // A company pre-approval skips the offer in the engine: go straight to `--yes` so progress, Cancel and caching work.
    if (p.policy?.action === "pre_approve") return confirmInstall(p, { preApproved: true });
    captureFocus();
    return run(p.id, "offer", async () => {
      setPanel(null);
      try {
        const r = await exec("plugins", "install", p.id);
        const offer = consentSummary(r);
        if (offer) {
          setPanel({ id: p.id, type: "consent", data: offer });
          say(`${offer.name}: confirm the ${offer.size} download from ${offer.source}.`);
        } else if (r?.installed) {
          // Policy changed on disk after the list loaded: report the pre-approved install and refresh.
          const reason = r.plugin?.policy?.reason ?? p.policy?.reason;
          say(`${p.name} was installed and verified under your company's pre-approval${reason ? ` (${reason})` : ""}.`);
          reload();
        }
      } catch (e) {
        setPanel({ id: p.id, type: "error", data: String(e) });
        say(`${p.name}: ${e}`);
      }
    });
  };

  const confirmInstall = async (p, { preApproved = false } = {}) => {
    const token = ++downloadTokenRef.current;
    setPanel(null);
    setDownload({ id: p.id });
    setCancelled((s) => { const n = new Set(s); n.delete(p.id); return n; });
    say(`Downloading ${p.name}.`);
    try {
      const r = await exec("plugins", "install", p.id, "--yes");
      if (downloadTokenRef.current !== token) return;
      if (preApproved || r?.pre_approved) {
        const reason = r?.plugin?.policy?.reason ?? p.policy?.reason;
        say(`${p.name} was installed and verified under your company's pre-approval${reason ? ` (${reason})` : ""}.`);
      } else {
        say(`${p.name} was installed: signature and SHA-256 verified.`);
      }
    } catch (e) {
      if (downloadTokenRef.current !== token) return;
      setPanel({ id: p.id, type: "error", data: String(e) });
      say(`${p.name} was not installed: ${e}`);
    } finally {
      if (downloadTokenRef.current === token) {
        setDownload((d) => (d?.id === p.id ? null : d));
        reload();
      }
    }
  };

  const cancelDownload = async (id) => {
    // Report a cancel only once the engine confirms it; otherwise keep the download's token and refresh.
    const ok = await cancel().catch(() => false);
    if (!ok) {
      reload();
      return;
    }
    downloadTokenRef.current += 1;
    setCancelled((s) => new Set(s).add(id));
    say("Download cancelled. Nothing was kept.");
    setDownload(null);
  };

  const verify = (p) =>
    run(p.id, "verify", async () => {
      setPanel(null);
      try {
        const res = verifySummary(await exec("plugins", "verify", p.id));
        setPanel({ id: p.id, type: "verify", data: res });
        say(res.text);
      } catch (e) {
        setPanel({ id: p.id, type: "verify", data: { ok: false, text: String(e) } });
        say(`${p.name}: ${e}`);
      }
      reload();
    });

  const verifyAll = () =>
    run(null, "verify-all", async () => {
      try {
        const res = verifySummary(await exec("plugins", "verify"));
        setHeader(res);
        say(res.text);
      } catch (e) {
        setHeader({ ok: false, text: String(e) });
        say(String(e));
      }
      reload();
    });

  const remove = (p) =>
    run(p.id, "remove", async () => {
      setPanel(null);
      try {
        const r = await exec("plugins", "remove", p.id);
        if (restartNeeded(r)) {
          setRestart({ id: p.id, name: p.name });
          say(`${p.name} is still in use by a Footnote worker. Restart the workers to finish removing it.`);
        } else if (r?.removed === false) {
          setPanel({ id: p.id, type: "error", data: `${p.name} is still on disk. Close anything using it, then try again.` });
          say(`${p.name} was not removed.`);
        } else {
          say(`${p.name} was removed.`);
        }
      } catch (e) {
        setPanel({ id: p.id, type: "error", data: String(e) });
        say(`${p.name} was not removed: ${e}`);
      }
      reload();
    });

  const restartWorkers = () =>
    run(restart.id, "restart", async () => {
      const { id, name } = restart;
      const kept = (error) => {
        say(error);
        setRestart((r) => r && { ...r, error });
      };
      try {
        const out = await exec("gpu", "restart");
        if (out?.live_worker_blocks_restart) {
          kept(`A Footnote worker is still running, so ${name} was not removed. Close the agents using it, then try again.`);
        } else {
          // `gpu restart` only finishes the GPU add-on's removal: any other plugin is removed again now.
          const removed = (id === "gpu-vulkan" && out?.removed_pending_addon === true)
            || (await exec("plugins", "remove", id))?.removed === true;
          if (removed) {
            say(`Workers restarted; ${name} was removed.`);
            setRestart(null);
          } else {
            kept(`Workers restarted, but ${name} is still on disk. Try again.`);
          }
        }
      } catch (e) {
        say(`The workers did not restart: ${e}`);
        setRestart((r) => r && { ...r, error: String(e) });
      }
      reload();
    });

  const askUpgrade = () => {
    const due = plugins.filter((p) => p.installed && (p.needs_upgrade || p.abi_mismatch));
    if (due.length > 0 && due.every((p) => p.policy?.action === "pre_approve")) {
      return confirmUpgrade(due.map((p) => p.id));
    }
    captureFocus();
    return run(null, "upgrade-offer", async () => {
      try {
        const res = upgradeSummary(await exec("plugins", "upgrade"));
        const failed = res.failed.map((f) => `${f.id}: ${f.error}`).join(" ");
        const upgradedText = res.upgraded.length > 0
          ? `Upgraded ${res.upgraded.map((u) => `${u.id} to ${u.to}`).join(", ")}; signatures and SHA-256 verified.`
          : "";
        if (res.upgraded.length > 0 || res.failed.length > 0) {
          setHeader(failed ? { ok: false, text: failed } : { ok: true, text: upgradedText });
          reload();
        }
        if (res.needsConsent) {
          setUpgrade(res);
          say(`${res.pending.length} plugin upgrade${res.pending.length === 1 ? "" : "s"} to confirm, ${res.totalSize}.`);
        } else if (res.upgraded.length > 0 || res.failed.length > 0) {
          setUpgrade(null);
          say(failed || upgradedText);
        } else {
          setUpgrade(res);
          say("Installed plugins already match this engine.");
        }
      } catch (e) {
        setUpgrade({ error: String(e) });
        say(String(e));
      }
    });
  };

  const confirmUpgrade = async (explicitIds) => {
    const token = ++downloadTokenRef.current;
    const ids = Array.isArray(explicitIds) ? explicitIds : (upgrade?.pending ?? []).map((u) => u.id);
    setUpgrade(null);
    setDownload({ id: UPGRADE, ids });
    setCancelled((s) => {
      const n = new Set(s);
      for (const id of ids) n.delete(id);
      return n;
    });
    say("Downloading plugin upgrades.");
    try {
      const res = upgradeSummary(await exec("plugins", "upgrade", "--yes"));
      if (downloadTokenRef.current !== token) return;
      const failed = res.failed.map((f) => `${f.id}: ${f.error}`).join(" ");
      setHeader(failed ? { ok: false, text: failed } : { ok: true, text: `Upgraded ${res.upgraded.map((u) => `${u.id} to ${u.to}`).join(", ") || "nothing"}; signatures and SHA-256 verified.` });
      say(failed || "Plugins upgraded and verified.");
    } catch (e) {
      if (downloadTokenRef.current !== token) return;
      setHeader({ ok: false, text: String(e) });
      say(String(e));
    } finally {
      if (downloadTokenRef.current === token) {
        setDownload(null);
        reload();
      }
    }
  };

  if (state.error) {
    return (
      <div className="body">
        <p className="warn" role="alert">The plugin list could not be read: {state.error}</p>
        <div className="actions"><button type="button" className="btn" onClick={reload}>Try again</button></div>
      </div>
    );
  }
  if (!state.data) return <div className="body"><span className="skel big" /><span className="skel" /></div>;

  const list = state.data;
  const installed = plugins.filter((p) => p.installed).length;
  const needsUpgrade = anyNeedsUpgrade(plugins);
  const anyDownload = Boolean(download) || externalJob;
  const locked = Boolean(busy) || anyDownload;

  return (
    <div className="body plugins">
      <section className="hero solo lglass sq" aria-labelledby="plugins-title">
        <div>
          <div className="kicker">Engine plugins</div>
          <h2 id="plugins-title" className="big">
            {installed} of {plugins.length} installed
          </h2>
          <div className="sub plugins-engine">
            <span>Engine <span className="mono">{list.engine_version}</span></span>
            <span>Plugin ABI <span className="mono">{list.abi_version}</span></span>
            <span>Platform <span className="mono">{list.platform}</span></span>
          </div>
        </div>
        <div className="end">
          {needsUpgrade && (
            <button type="button" className="btn primary" disabled={locked} onClick={askUpgrade}>
              {busy?.action === "upgrade-offer" ? "Checking…" : "Upgrade installed"}
            </button>
          )}
          <button type="button" className="btn" disabled={locked || installed === 0} onClick={verifyAll}>
            {busy?.action === "verify-all" ? "Verifying…" : "Verify all"}
          </button>
        </div>
      </section>

      <p className="plugins-lede">
        <ShieldCheck size={15} strokeWidth={1.9} aria-hidden="true" />
        <span>
          Plugins are optional parts of the engine, downloaded apart from it. Nothing is fetched until you confirm. Each file
          must carry an Ed25519 signature by a pinned Footnote release key and match its SHA-256 before it is placed, and is
          checked again before each use.
        </span>
      </p>

      <div className="sr-only" role="status" aria-live="polite">{live}</div>

      {header && (
        <p className={`plugins-note ${header.ok ? "ok" : "warn"}`} role={header.ok ? undefined : "alert"}>{header.text}</p>
      )}

      {upgrade && <UpgradePanel upgrade={upgrade} onConfirm={() => confirmUpgrade()} onClose={() => setUpgrade(null)} />}

      {restart && (
        <div className="confirm plugins-restart" role="group" aria-labelledby="plugins-restart-title">
          <p id="plugins-restart-title">
            <strong>{restart.name} is still loaded by a Footnote worker.</strong>
          </p>
          <p>
            The file stays until the workers stop. Restarting them stops current background embedding and removes it; the
            work resumes on its own.
          </p>
          {restart.error && <p className="warn small" role="alert">{restart.error}</p>}
          <div className="actions">
            <button type="button" className="btn primary" disabled={Boolean(busy)} onClick={restartWorkers}>
              {busy?.action === "restart" ? "Restarting…" : "Restart workers"}
            </button>
            <button type="button" className="btn" disabled={Boolean(busy)} onClick={() => setRestart(null)}>Later</button>
          </div>
        </div>
      )}

      <ul className="plugin-list" aria-label="Engine plugins">
        {plugins.map((p) => {
          const job = pluginJob(jobs, p);
          const mine = download
            && (download.id === p.id || (download.id === UPGRADE && (download.ids ?? []).includes(p.id)));
          const downloading = !cancelled.has(p.id) && (mine || Boolean(job));
          return (
            <PluginCard
              exec={exec}
              listFolders={listFolders}
              key={p.id}
              p={p}
              job={job}
              downloading={downloading}
              busy={busy}
              locked={locked}
              panel={panel?.id === p.id ? panel : null}
              closePanel={() => setPanel(null)}
              onInstall={() => askInstall(p)}
              onConfirm={() => confirmInstall(p)}
              onCancel={() => cancelDownload(p.id)}
              onVerify={() => verify(p)}
              onAskRemove={() => { captureFocus(); setPanel({ id: p.id, type: "remove" }); }}
              onRemove={() => remove(p)}
              onUpgrade={askUpgrade}
              onFileInstalled={(r, path) => {
                say(`${p.name} was installed from ${path}: signature and SHA-256 verified.`);
                setPanel(null);
                if (r) reload();
              }}
            />
          );
        })}
      </ul>
    </div>
  );
}

function PluginCard({ p, job, downloading, busy, locked, panel, closePanel, onInstall, onConfirm, onCancel, onVerify, onAskRemove, onRemove, onUpgrade, onFileInstalled, exec, listFolders }) {
  const status = pluginStatus(p);
  const { label, tone } = STATUS[status];
  const policy = policyLabel(p.policy);
  const pct = progressPercent(job);
  const mineBusy = busy?.id === p.id ? busy.action : null;
  const titleId = `plugin-${p.id}`;
  const version = p.installed_version ?? p.version;
  const abi = p.abi_version ?? p.required_abi_version;
  return (
    <li className={`card sq lit plugin-card${status === "verified" ? " on" : ""}`} aria-labelledby={titleId}>
      <header className="mc-head">
        <h3 id={titleId}>{p.name}</h3>
        <span className={`plugin-badge ${tone}`}>
          {status === "blocked" && <Lock size={11} strokeWidth={2.2} aria-hidden="true" />}
          {label}
        </span>
      </header>
      <p className="mc-role"><span className="chip">{p.id}</span> {p.purpose}</p>

      <dl className="plugin-meta">
        <div><dt>Size</dt><dd className="mono">{formatBytes(p.installed ? p.size_bytes ?? p.estimated_bytes : p.estimated_bytes)}</dd></div>
        <div>
          <dt>Version</dt>
          <dd className="mono">
            {version}
            {p.installed && p.needs_upgrade && p.version !== version && <span className="warn"> → {p.version}</span>}
          </dd>
        </div>
        <div>
          <dt>ABI</dt>
          <dd className="mono">
            {abi}
            {p.abi_mismatch && <span className="warn"> · engine loads {p.required_abi_version}</span>}
          </dd>
        </div>
        <div><dt>Last verified</dt><dd>{p.installed ? formatVerified(p.last_verified) : "–"}</dd></div>
        <div className="wide">
          <dt>Source</dt>
          <dd className="mono plugin-src">
            {isHttps(p.source) ? p.source : <span className="warn">{p.source || "unknown"} (not HTTPS)</span>}
          </dd>
        </div>
        {p.installed && p.path && (
          <div className="wide"><dt>Installed at</dt><dd className="mono plugin-src">{p.path}</dd></div>
        )}
        {!p.installed && p.trigger && (
          <div className="wide"><dt>Offered when</dt><dd>{p.trigger}</dd></div>
        )}
      </dl>

      {policy && <p className="policy">{policy}</p>}

      {downloading && (
        <div className="gpu-progress plugin-progress">
          <span className="shimmer">
            Downloading and verifying {p.name}{pct != null ? ` · ${pct} %` : "…"}
          </span>
          <progress max={100} value={pct ?? undefined} aria-label={`Downloading ${p.name}`} />
          <span className="mono dimmed small">
            {job?.total ? `${formatBytes(job.done ?? 0)} / ${formatBytes(job.total)}` : "Preparing download…"}
          </span>
          <button type="button" className="btn" onClick={onCancel}>Cancel</button>
        </div>
      )}

      {panel?.type === "consent" && <ConsentPanel offer={panel.data} onConfirm={onConfirm} onClose={closePanel} />}

      {panel?.type === "remove" && (
        <div className="confirm" role="group" aria-labelledby={`${titleId}-rm`} onKeyDown={(e) => e.key === "Escape" && closePanel()}>
          <p id={`${titleId}-rm`}><strong>Remove {p.name}?</strong></p>
          <p>
            Its file and install record are deleted. Features that use it stop until it is installed again
            ({formatBytes(p.estimated_bytes)} download).
          </p>
          <div className="actions">
            <button type="button" className="btn warn-btn" disabled={Boolean(busy)} onClick={onRemove}>
              {mineBusy === "remove" ? "Removing…" : "Remove"}
            </button>
            <button type="button" className="btn" disabled={Boolean(busy)} onClick={closePanel} autoFocus>Keep</button>
          </div>
        </div>
      )}

      {panel?.type === "verify" && (
        <p className={`plugins-note ${panel.data.ok ? "ok" : "warn"}`} role={panel.data.ok ? undefined : "alert"}>{panel.data.text}</p>
      )}
      {panel?.type === "error" && <p className="plugins-note warn" role="alert">{panel.data}</p>}

      <footer className="mc-foot plugin-actions">
        {p.installed ? (
          <>
            {(p.needs_upgrade || p.abi_mismatch) && (
              <button type="button" className="btn primary" disabled={locked || status === "blocked"} onClick={onUpgrade}
                aria-label={`Upgrade ${p.name}`}>
                Upgrade
              </button>
            )}
            <button type="button" className="btn" disabled={locked} onClick={onVerify} aria-label={`Verify ${p.name}`}>
              {mineBusy === "verify" ? "Verifying…" : "Verify"}
            </button>
            <button type="button" className="btn" disabled={locked} onClick={onAskRemove} aria-label={`Remove ${p.name}`}>
              Remove
            </button>
          </>
        ) : (
          <>
            <button type="button" className="btn primary" disabled={!canInstall(p) || locked} onClick={onInstall}
              aria-label={`Install ${p.name}, ${formatBytes(p.estimated_bytes)}`}>
              {mineBusy === "offer" ? "Reading offer…" : "Install"}
            </button>
            <InstallPluginFile id={p.id} name={p.name} disabled={!canInstall(p) || locked} done={onFileInstalled} run={exec} listFolders={listFolders} />
          </>
        )}
      </footer>
    </li>
  );
}

/** The engine's offer, shown in full before anything is fetched; only Download and install sends `--yes`. */
function ConsentPanel({ offer, onConfirm, onClose }) {
  const ref = useRef(null);
  useEffect(() => { ref.current?.focus(); }, []);
  const id = `consent-${offer.id}`;
  const { checks } = offer;
  return (
    <div className="confirm plugin-consent" role="group" aria-labelledby={id} tabIndex={-1} ref={ref}
      onKeyDown={(e) => e.key === "Escape" && onClose()}>
      <p id={id}><strong>Download {offer.name}?</strong></p>
      <dl className="plugin-meta consent-meta">
        <div><dt>Why</dt><dd>{offer.reason}</dd></div>
        <div><dt>Download</dt><dd className="mono">{offer.size}</dd></div>
        <div><dt>Version</dt><dd className="mono">{offer.version} · ABI {offer.abi} · {offer.platform}</dd></div>
        <div className="wide">
          <dt>Source</dt>
          <dd className="mono plugin-src">{offer.httpsSource ? offer.source : <span className="warn">{offer.source} (not HTTPS)</span>}</dd>
        </div>
        <div className="wide">
          <dt>Checks</dt>
          <dd>
            <ul className="consent-checks">
              {checks.signature && (
                <li>Ed25519 signature by a pinned Footnote release key{checks.keyId && <> (key id <span className="mono">{checks.keyId}</span>)</>}</li>
              )}
              {checks.sha256 && <li>SHA-256 of the file{checks.pinned ? ", pinned in this engine" : ""}, checked before it is placed</li>}
              <li>Engine version, ABI and company policy checked again before each use</li>
            </ul>
          </dd>
        </div>
      </dl>
      <p className="small dimmed">Nothing has been downloaded yet. The same command in a terminal: <code className="mono">{offer.command}</code></p>
      <div className="actions">
        <button type="button" className="btn primary" disabled={!offer.httpsSource} onClick={onConfirm}>
          Download and install · {offer.size}
        </button>
        <button type="button" className="btn" onClick={onClose}>Not now</button>
      </div>
    </div>
  );
}

function UpgradePanel({ upgrade, onConfirm, onClose }) {
  if (upgrade.error) {
    return (
      <div className="confirm" role="alert">
        <p><strong>The upgrade check failed.</strong></p>
        <p>{upgrade.error}</p>
        <div className="actions"><button type="button" className="btn" onClick={onClose}>Close</button></div>
      </div>
    );
  }
  return (
    <div className="confirm plugin-consent" role="group" aria-labelledby="plugins-upgrade-title" onKeyDown={(e) => e.key === "Escape" && onClose()}>
      <p id="plugins-upgrade-title">
        <strong>{upgrade.needsConsent ? `Download ${upgrade.pending.length} plugin upgrade${upgrade.pending.length === 1 ? "" : "s"}?` : "Installed plugins already match this engine."}</strong>
      </p>
      {upgrade.pending.length > 0 && (
        <ul className="consent-checks upgrade-list">
          {upgrade.pending.map((u) => (
            <li key={u.id}>
              <span className="mono">{u.id}</span> {u.from ?? "?"} → {u.to} · {formatBytes(u.size_bytes)} ·{" "}
              <span className="mono plugin-src">{u.source}</span>
            </li>
          ))}
        </ul>
      )}
      {upgrade.failed.length > 0 && (
        <ul className="consent-checks">
          {upgrade.failed.map((f) => <li key={f.id} className="warn">{f.id}: {f.error}</li>)}
        </ul>
      )}
      {upgrade.needsConsent && (
        <p className="small dimmed">
          Each file is checked against its Ed25519 signature and SHA-256 before it replaces the installed one; a failed upgrade
          keeps the installed file. Nothing has been downloaded yet.
        </p>
      )}
      <div className="actions">
        {upgrade.needsConsent && (
          <button type="button" className="btn primary" onClick={onConfirm}>Download and upgrade · {upgrade.totalSize}</button>
        )}
        <button type="button" className="btn" onClick={onClose} autoFocus={!upgrade.needsConsent}>{upgrade.needsConsent ? "Not now" : "Close"}</button>
      </div>
    </div>
  );
}
