import { useEffect, useMemo, useRef, useState } from "react";
import { AlertTriangle, CheckCircle2, RefreshCw, RotateCcw, ShieldAlert } from "lucide-react";
import { footnote, num } from "./data.js";
import { PathPill, toast } from "./ui.jsx";

/** Classify readiness `summary.code_graph` + `code_graph` criterion into distinct UI states. */
export function classifyGraphHealth(readiness) {
  const codeGraph = readiness?.summary?.code_graph ?? "unknown";
  const criterion = (readiness?.criteria ?? []).find((c) => c?.id === "code_graph") ?? null;
  const evidence = criterion?.evidence ?? null;
  const fix = criterion?.fix ?? null;

  if (codeGraph === "absent") {
    return {
      state: "absent",
      label: "Absent",
      tone: "warn",
      detail: criterion?.detail ?? "No code graph found for this repository.",
      evidence,
      fix,
    };
  }
  if (codeGraph === "unavailable") {
    return {
      state: "inaccessible",
      label: "Inaccessible",
      tone: "warn",
      detail: criterion?.detail ?? "Code graph could not be opened read-only.",
      evidence,
      fix,
    };
  }
  if (codeGraph === "not_built") {
    return {
      state: "not_built",
      label: "Not built",
      tone: "muted",
      detail: criterion?.detail ?? "Binary was built without code graph support.",
      evidence,
      fix,
    };
  }
  if (codeGraph === "used") {
    if (criterion?.passed) {
      return {
        state: "fresh",
        label: "Fresh",
        tone: "acc",
        detail: criterion.detail ?? "Code graph is up to date.",
        evidence,
        fix: null,
      };
    }
    return {
      state: "stale",
      label: "Stale",
      tone: "warn",
      detail: criterion?.detail ?? "Code graph is stale.",
      evidence,
      fix,
    };
  }
  return {
    state: "unknown",
    label: "Unknown",
    tone: "muted",
    detail: criterion?.detail ?? "Code graph status unavailable.",
    evidence,
    fix,
  };
}

/** Classify a stale anchor entry into `disappeared`, `renamed`, or `modified`. */
export function classifyStaleAnchor(item) {
  const reason = item?.reason ?? "";
  const suggestions = Array.isArray(item?.suggestions) ? item.suggestions : [];
  if (reason === "symbol_removed_in_modified_file") {
    return { category: "modified", label: "Modified", tone: "warn" };
  }
  if (suggestions.length > 0) {
    return { category: "renamed", label: "Renamed", tone: "acc" };
  }
  return { category: "disappeared", label: "Disappeared", tone: "warn" };
}

/**
 * On-demand Readiness & Stale Code Anchors diagnostics for a selected project (#661).
 * Never polls; switching projects clears stale output immediately.
 */
export default function ProjectHealth({ projects, exec = footnote, onIndexProject }) {
  const localProjects = useMemo(
    () =>
      (projects?.projects ?? [])
        .map((p) => ({ ...p, root: p.root ?? p.path }))
        .filter((p) => p?.exists !== false && typeof p.root === "string" && p.root !== ""),
    [projects],
  );

  const [selectedRoot, setSelectedRoot] = useState(() => localProjects[0]?.root ?? "");
  const [loading, setLoading] = useState(false);
  const [readiness, setReadiness] = useState(null);
  const [staleReport, setStaleReport] = useState(null);
  const [readinessError, setReadinessError] = useState(null);
  const [staleError, setStaleError] = useState(null);
  const [proposal, setProposal] = useState(null);
  const [undoMap, setUndoMap] = useState({});
  const [busyAction, setBusyAction] = useState(null);
  const genRef = useRef(0);

  const clearDiagnostics = () => {
    genRef.current += 1;
    setLoading(false);
    setReadiness(null);
    setStaleReport(null);
    setReadinessError(null);
    setStaleError(null);
    setProposal(null);
    setUndoMap({});
    setBusyAction(null);
  };

  useEffect(() => {
    if (localProjects.length === 0) {
      if (selectedRoot !== "") {
        setSelectedRoot("");
        clearDiagnostics();
      }
      return;
    }
    if (!localProjects.some((p) => p.root === selectedRoot)) {
      setSelectedRoot(localProjects[0].root);
      clearDiagnostics();
    }
  }, [localProjects, selectedRoot]);

  const selectedProject = localProjects.find((p) => p.root === selectedRoot) ?? null;

  const handleSelectProject = (nextRoot) => {
    if (nextRoot === selectedRoot) return;
    setSelectedRoot(nextRoot);
    clearDiagnostics();
  };

  const refreshStaleOnly = async (root, gen) => {
    try {
      const res = await exec("memory-clean", "--stale-anchors", "--root", root);
      if (gen === genRef.current) {
        setStaleReport(res);
        setStaleError(null);
      }
    } catch (e) {
      if (gen === genRef.current) {
        setStaleError(String(e?.message ?? e ?? "Stale-anchor check failed"));
      }
    }
  };

  const runDiagnostics = async () => {
    if (!selectedRoot || loading) return;
    const gen = ++genRef.current;
    setLoading(true);
    setReadinessError(null);
    setStaleError(null);
    setProposal(null);

    const [rRes, sRes] = await Promise.allSettled([
      Promise.resolve().then(() => exec("readiness", selectedRoot, "--json")),
      Promise.resolve().then(() => exec("memory-clean", "--stale-anchors", "--root", selectedRoot)),
    ]);

    if (gen !== genRef.current) return;

    if (rRes.status === "fulfilled") {
      setReadiness(rRes.value);
    } else {
      setReadiness(null);
      setReadinessError(String(rRes.reason?.message ?? rRes.reason ?? "Readiness check failed"));
    }

    if (sRes.status === "fulfilled") {
      setStaleReport(sRes.value);
    } else {
      setStaleReport(null);
      setStaleError(String(sRes.reason?.message ?? sRes.reason ?? "Stale-anchor check failed"));
    }

    setLoading(false);
  };

  const openProposal = (entry, sa) => {
    const suggestions = Array.isArray(sa.suggestions) ? sa.suggestions : [];
    setProposal({
      memoryId: entry.id,
      scope: entry.scope,
      text: entry.text,
      oldAnchor: sa.anchor,
      newAnchor: suggestions[0] ?? "",
      suggestions,
    });
  };

  const confirmReanchor = async () => {
    if (!proposal || busyAction) return;
    const nextAnchor = proposal.newAnchor.trim();
    if (!nextAnchor || nextAnchor === proposal.oldAnchor) return;
    const gen = genRef.current;
    setBusyAction(`reanchor:${proposal.memoryId}`);
    try {
      await exec(
        "memory-clean",
        "--reanchor",
        String(proposal.memoryId),
        "--from",
        proposal.oldAnchor,
        "--to",
        nextAnchor,
      );
      if (gen !== genRef.current) return;
      setUndoMap((prev) => ({
        ...prev,
        [proposal.memoryId]: { from: proposal.oldAnchor, to: nextAnchor },
      }));
      toast(`Re-anchored memory #${proposal.memoryId}`);
      setProposal(null);
      await refreshStaleOnly(selectedRoot, gen);
    } catch (e) {
      toast(String(e?.message ?? e ?? "Re-anchor failed"), "warn");
    } finally {
      if (gen === genRef.current) setBusyAction(null);
    }
  };

  const undoReanchor = async (memoryId) => {
    if (busyAction) return;
    const gen = genRef.current;
    setBusyAction(`undo:${memoryId}`);
    try {
      await exec("memory-clean", "--undo-reanchor", String(memoryId));
      if (gen !== genRef.current) return;
      setUndoMap((prev) => {
        const next = { ...prev };
        delete next[memoryId];
        return next;
      });
      toast(`Restored anchor on memory #${memoryId}`);
      await refreshStaleOnly(selectedRoot, gen);
    } catch (e) {
      toast(String(e?.message ?? e ?? "Undo re-anchor failed"), "warn");
    } finally {
      if (gen === genRef.current) setBusyAction(null);
    }
  };

  const graphHealth = readiness ? classifyGraphHealth(readiness) : null;
  const failedCriteria = (readiness?.criteria ?? []).filter((c) => c && !c.passed && c.id !== "code_graph");
  const staleEntries = staleReport?.stale ?? [];
  const undoEntries = Object.entries(undoMap);

  return (
    <div className="card surface sq lit inbox-health-card" data-testid="project-health">
      <div className="inbox-sec-head">
        <h3>Readiness &amp; Stale Code Anchors</h3>
        <div className="health-controls">
          {localProjects.length > 0 && (
            <label className="health-select-label">
              <span className="sr-only">Project</span>
              <select
                aria-label="Project"
                className="health-select"
                value={selectedRoot}
                onChange={(e) => handleSelectProject(e.target.value)}
              >
                {localProjects.map((p) => (
                  <option key={p.root} value={p.root}>
                    {p.name || p.root}
                  </option>
                ))}
              </select>
            </label>
          )}
          <button
            type="button"
            className="btn primary"
            disabled={!selectedRoot || loading}
            onClick={runDiagnostics}
          >
            <RefreshCw size={14} strokeWidth={1.75} className={loading ? "spin" : undefined} aria-hidden="true" />
            <span>{loading ? "Checking…" : readiness || staleReport ? "Re-check" : "Check health"}</span>
          </button>
        </div>
      </div>

      {localProjects.length === 0 ? (
        <p className="empty small">No local projects available for on-demand diagnostics.</p>
      ) : (
        <>
          {!loading && !readiness && !staleReport && !readinessError && !staleError && (
            <p className="dimmed small">
              On-demand only: run a check to inspect code graph freshness, readiness evidence, and stale memory anchors for{" "}
              <strong>{selectedProject?.name || selectedRoot}</strong>.
            </p>
          )}

          {loading && (
            <p className="dimmed small" role="status">
              Running readiness and stale-anchor diagnostics…
            </p>
          )}

          {(readinessError || staleError) && (
            <div className="inbox-error card surface sq" role="alert">
              <AlertTriangle size={16} strokeWidth={1.75} className="warn" aria-hidden="true" />
              <div>
                <strong>
                  {readinessError && staleError
                    ? "Diagnostics failed"
                    : readinessError
                      ? "Readiness check failed"
                      : "Stale-anchor check failed"}
                </strong>
                {readinessError && <p className="dimmed small">{readinessError}</p>}
                {staleError && <p className="dimmed small">{staleError}</p>}
              </div>
            </div>
          )}

          {graphHealth && (
            <div className="health-block" data-testid="graph-health-block">
              <div className="inbox-sec-head">
                <div className="health-status-row">
                  <strong>Code Graph</strong>
                  <span className={`chip ${graphHealth.tone}`}>{graphHealth.label}</span>
                  {readiness?.level != null && (
                    <span className="chip muted">
                      Level {num(readiness.level)}/5 ({num(readiness.summary?.passed ?? 0)}/{num(readiness.summary?.total ?? 0)})
                    </span>
                  )}
                </div>
                {graphHealth.state === "absent" && onIndexProject && selectedProject && (
                  <button type="button" className="btn" onClick={() => onIndexProject(selectedProject)}>
                    Build graph
                  </button>
                )}
              </div>
              <p className="dimmed small">{graphHealth.detail}</p>
              {graphHealth.evidence && (
                <div className="files">
                  Evidence: <code>{graphHealth.evidence}</code>
                </div>
              )}
              {graphHealth.fix && (
                <div className="files">
                  Fix: <code>{graphHealth.fix}</code>
                </div>
              )}
              {failedCriteria.length > 0 && (
                <ul className="inbox-health-list">
                  {failedCriteria.slice(0, 5).map((c) => (
                    <li key={c.id} className="inbox-health-row">
                      <span className="inbox-row-name">{c.id}</span>
                      <span className="dimmed small">{c.detail}</span>
                      {c.evidence && <code>{c.evidence}</code>}
                    </li>
                  ))}
                </ul>
              )}
            </div>
          )}

          {undoEntries.length > 0 && (
            <div className="health-block" data-testid="reanchor-undo-list">
              <strong>Reversible re-anchors</strong>
              <ul className="inbox-health-list">
                {undoEntries.map(([id, info]) => (
                  <li key={id} className="inbox-health-row">
                    <span className="chip acc">#{id}</span>
                    <span className="dimmed small">
                      <code>{info.from}</code> → <code>{info.to}</code>
                    </span>
                    <button
                      type="button"
                      className="btn"
                      disabled={busyAction !== null}
                      onClick={() => undoReanchor(id)}
                    >
                      <RotateCcw size={13} strokeWidth={1.75} aria-hidden="true" />
                      <span>{busyAction === `undo:${id}` ? "Undoing…" : "Undo re-anchor"}</span>
                    </button>
                  </li>
                ))}
              </ul>
            </div>
          )}

          {proposal && (
            <div className="health-proposal card surface sq" role="region" aria-label="Confirm re-anchor">
              <div className="inbox-sec-head">
                <strong>Confirm re-anchor for memory #{proposal.memoryId}</strong>
                <span className="chip muted">{proposal.scope}</span>
              </div>
              <p className="dimmed small">{proposal.text}</p>
              <div className="files">
                Old anchor: <code>{proposal.oldAnchor}</code>
              </div>
              <label className="health-input-row">
                <span className="dimmed small">Proposed new anchor:</span>
                <input
                  type="text"
                  aria-label="Proposed new anchor"
                  className="health-input"
                  value={proposal.newAnchor}
                  onChange={(e) => setProposal((prev) => ({ ...prev, newAnchor: e.target.value }))}
                />
              </label>
              {proposal.suggestions.length > 1 && (
                <div className="inbox-actions">
                  {proposal.suggestions.map((s) => (
                    <button
                      key={s}
                      type="button"
                      className="btn"
                      onClick={() => setProposal((prev) => ({ ...prev, newAnchor: s }))}
                    >
                      {s}
                    </button>
                  ))}
                </div>
              )}
              <div className="inbox-actions">
                <button
                  type="button"
                  className="btn primary"
                  disabled={
                    busyAction !== null ||
                    !proposal.newAnchor.trim() ||
                    proposal.newAnchor.trim() === proposal.oldAnchor
                  }
                  onClick={confirmReanchor}
                >
                  {busyAction === `reanchor:${proposal.memoryId}` ? "Applying…" : "Confirm re-anchor"}
                </button>
                <button
                  type="button"
                  className="btn"
                  disabled={busyAction !== null}
                  onClick={() => setProposal(null)}
                >
                  Cancel
                </button>
              </div>
            </div>
          )}

          {staleReport && (
            <div className="health-block" data-testid="stale-anchors-block">
              <div className="inbox-sec-head">
                <div className="health-status-row">
                  <ShieldAlert size={14} strokeWidth={1.75} aria-hidden="true" />
                  <strong>Stale Code Anchors</strong>
                  <span className={`chip ${staleEntries.length > 0 ? "warn" : "acc"}`}>
                    {num(staleReport.counts?.stale_anchors ?? staleEntries.length)}
                  </span>
                </div>
                {staleReport.counts && (
                  <span className="dimmed small">
                    Checked {num(staleReport.counts.checked_memories ?? 0)} memories / {num(staleReport.counts.checked_anchors ?? 0)} anchors
                  </span>
                )}
              </div>

              {staleEntries.length === 0 ? (
                <p className="empty small">
                  <CheckCircle2 size={14} strokeWidth={1.75} className="inbox-ok-ic" aria-hidden="true" />{" "}
                  <span>No stale code anchors found for this project.</span>
                </p>
              ) : (
                <ul className="inbox-health-list">
                  {staleEntries.map((entry) => (
                    <li key={entry.id} className="health-stale-entry">
                      <div className="inbox-sec-head">
                        <span className="inbox-row-name">Memory #{entry.id}</span>
                        <span className="chip muted">{entry.scope}</span>
                      </div>
                      <p className="dimmed small">{entry.text}</p>
                      <ul className="inbox-health-list">
                        {(entry.stale_anchors ?? []).map((sa) => {
                          const cat = classifyStaleAnchor(sa);
                          return (
                            <li key={`${entry.id}:${sa.anchor}`} className="inbox-health-row">
                              <span className={`chip ${cat.tone}`}>{cat.label}</span>
                              <code>{sa.anchor}</code>
                              {sa.suggestions?.length > 0 && (
                                <span className="dimmed small">
                                  → <code>{sa.suggestions[0]}</code>
                                </span>
                              )}
                              <button
                                type="button"
                                className="btn"
                                disabled={busyAction !== null}
                                onClick={() => openProposal(entry, sa)}
                              >
                                Propose re-anchor
                              </button>
                            </li>
                          );
                        })}
                      </ul>
                    </li>
                  ))}
                </ul>
              )}
            </div>
          )}

          {selectedProject && (
            <div className="health-footer">
              <PathPill path={selectedProject.root} keep={2} />
            </div>
          )}
        </>
      )}
    </div>
  );
}
