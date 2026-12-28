import { useState } from "react";
import { footnote, mb, num } from "./data.js";
import { autoDocsConsentLabel, autoDocsOffReason, canApprovePending, formatLibList, passiveDocJobs, pendingAutoDocs, promptTitle, quarantinedSummary } from "./autoDocs.js";
import { Switch, Tip, clip, toast } from "./ui.jsx";

export function AutoDocsPanel({ autoDocs, autoEnabled, autoLocked, crawlerEnabled = true, activeJobs, onChanged }) {
  const [busyProjects, setBusyProjects] = useState(() => new Set());
  const [togglingGlobal, setTogglingGlobal] = useState(false);
  const pending = pendingAutoDocs(autoDocs, crawlerEnabled);
  const projects = autoDocs?.projects ?? [];
  const qSummary = quarantinedSummary(projects);
  const approveAllowed = canApprovePending({ autoEnabled, autoLocked, crawlerEnabled });
  const offReason = autoDocsOffReason(autoEnabled, autoLocked);

  const answer = async (projectRoot, yes) => {
    setBusyProjects((s) => new Set(s).add(projectRoot));
    try {
      if (yes && !autoEnabled) {
        await footnote("config", "set", "library.auto_docs", "true");
      }
      await footnote("docs", "auto", yes ? "--yes" : "--no", projectRoot);
      toast(yes ? "Queued library docs." : "Skipped auto-fetching docs for this project.");
      onChanged?.();
    } catch (e) {
      toast(String(e), "warn");
    } finally {
      setBusyProjects((s) => {
        const next = new Set(s);
        next.delete(projectRoot);
        return next;
      });
    }
  };

  const toggleGlobal = async (next) => {
    setTogglingGlobal(true);
    try {
      await footnote("config", "set", "library.auto_docs", String(next));
      onChanged?.();
    } catch (e) {
      toast(String(e), "warn");
    } finally {
      setTogglingGlobal(false);
    }
  };

  if (pending.length === 0 && projects.length === 0 && activeJobs.length === 0 && autoEnabled) {
    return null;
  }

  return (
    <section className="card setting sq lit" aria-labelledby="auto-docs-title">
      <div className="title">
        <h2 id="auto-docs-title">Auto-fetch project library docs</h2>
        <span className="toggle">
          <span aria-hidden="true">{autoEnabled ? "On" : "Off"}</span>
          <Switch
            checked={autoEnabled}
            labelledBy="auto-docs-title"
            disabled={autoLocked || togglingGlobal}
            onChange={toggleGlobal}
          />
        </span>
      </div>
      <p className="copy">
        After <code>footnote code-index</code> detects a project's stack, Footnote asks once before contacting registries (crates.io, PyPI, npm) and caches its docs in the background.
      </p>
      {!autoEnabled && (
        <p className="policy" role="status">
          <strong>Auto-fetch is off.</strong> {offReason}
        </p>
      )}
      {!crawlerEnabled && (
        <p className="policy" role="status">
          <strong>Web crawler is off.</strong> Online doc fetching is paused while Library is in offline mode.
        </p>
      )}
      {qSummary.count > 0 && (
        <p className="policy" role="status">
          <strong>{num(qSummary.count)} {qSummary.count === 1 ? "page" : "pages"} quarantined during auto-fetch</strong>{" "}
          ({qSummary.sites.join(", ")}). Flagged pages were excluded from local corpora.
        </p>
      )}

      {pending.map((p) => (
        <div key={p.root} className="confirm" role="region" aria-label={promptTitle(p)}>
          <p>
            <strong>{promptTitle(p)}</strong> <span className="dimmed">({p.name})</span>
          </p>
          <p className="small">
            <strong>Libraries:</strong> {formatLibList(p.libraries, 8)}
          </p>
          {p.hosts?.length > 0 && (
            <p className="small dimmed">
              <strong>Hosts to contact:</strong> <span className="mono">{p.hosts.join(", ")}</span>
            </p>
          )}
          {!autoEnabled && (
            <p className="small dimmed">
              {autoLocked
                ? "Cannot enable: library.auto_docs is locked off by policy."
                : "Approving turns on Auto-fetch and caches these docs from the hosts above."}
            </p>
          )}
          <div className="actions">
            <button
              type="button"
              className="btn primary"
              disabled={busyProjects.has(p.root) || !approveAllowed}
              onClick={() => answer(p.root, true)}
            >
              {busyProjects.has(p.root) ? "Fetching…" : autoEnabled ? "Yes, fetch docs" : "Enable & fetch docs"}
            </button>
            <button
              type="button"
              className="btn"
              disabled={busyProjects.has(p.root)}
              onClick={() => answer(p.root, false)}
            >
              No, skip
            </button>
          </div>
        </div>
      ))}

      {activeJobs.length > 0 && (
        <ul className="rows auto-docs-jobs" aria-label="Background library jobs">
          {activeJobs.map((j) => (
            <li key={j.id} className="line-row surface sq lit">
              <span className="cell-name">{j.kind === "docs.crawl" ? `Crawling ${j.label}` : `Embedding ${j.label}`}</span>
              <span className="shimmer small">
                {j.total ? `${j.done ?? 0} / ${j.total} ${j.unit ?? ""}` : "Running"}
              </span>
            </li>
          ))}
        </ul>
      )}

      {projects.filter((p) => p.consent !== "pending").length > 0 && (
        <ul className="rows auto-docs-projects" aria-label="Project auto-docs settings">
          {projects
            .filter((p) => p.consent !== "pending")
            .map((p) => {
              const pq = Number(p.last_run?.quarantined ?? 0);
              return (
                <li key={p.root} className="line-row surface sq lit">
                  <span className="cell-name">{p.name}</span>
                  <span className="cell-dim mono">{clip(p.root, 36)}</span>
                  <span className="auto-docs-state">
                    <span className={`state-dot${p.consent === "yes" ? "" : " idle"}`}>
                      {autoDocsConsentLabel(p.consent)}
                    </span>
                    {pq > 0 && <span className="state-dot warn">{num(pq)} quarantined</span>}
                  </span>
                  <button
                    type="button"
                    className="btn"
                    disabled={busyProjects.has(p.root) || !autoEnabled || (!crawlerEnabled && p.consent !== "yes")}
                    onClick={() => answer(p.root, p.consent !== "yes")}
                  >
                    {p.consent === "yes" ? "Turn off" : "Fetch now"}
                  </button>
                </li>
              );
            })}
        </ul>
      )}
    </section>
  );
}

export default AutoDocsPanel;
