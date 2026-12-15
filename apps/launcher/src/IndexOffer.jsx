import { useEffect, useId, useLayoutEffect, useRef, useState } from "react";
import { AlertTriangle, CheckCircle2, GitFork, X } from "lucide-react";
import { footnote } from "./data.js";
import { num } from "./format.js";
import { PathPill, toast } from "./ui.jsx";

export const LARGE_REPO_FILES = 5_000;
export const LARGE_REPO_BYTES = 50 * 1024 * 1024;

/** Format byte volume concisely for repository size previews. */
export function formatBytes(bytes) {
  if (typeof bytes !== "number" || !Number.isFinite(bytes) || bytes < 0) return "–";
  if (bytes < 1024) return `${num(bytes)} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1).replace(/\.0$/, "")} KB`;
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1).replace(/\.0$/, "")} MB`;
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(2).replace(/\.00$/, "")} GB`;
}

/** Whether a preview requires explicit extra confirmation before indexing. */
export function isLargePreview(preview) {
  if (!preview || typeof preview !== "object") return false;
  return Boolean(
    preview.truncated ||
      preview.large_repo ||
      (typeof preview.files === "number" && preview.files >= LARGE_REPO_FILES) ||
      (typeof preview.bytes === "number" && preview.bytes >= LARGE_REPO_BYTES),
  );
}

/**
 * Shared confirmation dialog for single or batch `code-index` execution (#656).
 * Runs read-only `code-index --preview <root>` first and executes `code-index <root>`
 * only after explicit user confirmation.
 */
export default function IndexOffer({
  repos = [],
  onClose,
  onDone,
  onOfferChoice,
  exec = footnote,
}) {
  const list = Array.isArray(repos) ? repos.filter((r) => r?.root) : [];
  const isOpen = list.length > 0;
  const isBatch = list.length > 1;
  const dialogRef = useRef(null);
  const titleId = useId();
  const previewGen = useRef(0);
  const cancelledRef = useRef(false);

  const [selected, setSelected] = useState(() => new Set());
  const [previews, setPreviews] = useState({});
  const [results, setResults] = useState({});
  const [largeConfirmed, setLargeConfirmed] = useState(false);
  const [phase, setPhase] = useState("preview"); // "preview" | "running" | "summary"
  const [cancelling, setCancelling] = useState(false);
  const [prefBusy, setPrefBusy] = useState(false);

  const reposKey = list.map((r) => r.root).join("\0");

  useLayoutEffect(() => {
    const d = dialogRef.current;
    if (!d) return;
    if (isOpen && !d.open) {
      if (typeof d.showModal === "function") {
        try {
          d.showModal();
        } catch {
          d.setAttribute("open", "");
        }
      } else {
        d.setAttribute("open", "");
      }
    } else if (!isOpen && d.open) {
      if (typeof d.close === "function") {
        try {
          d.close();
        } catch {
          d.removeAttribute("open");
        }
      } else {
        d.removeAttribute("open");
      }
    }
  }, [isOpen]);

  useEffect(() => {
    const d = dialogRef.current;
    if (!d) return undefined;
    const handleCancel = (e) => {
      if (phase === "running") {
        e.preventDefault();
        cancelledRef.current = true;
        setCancelling(true);
        return;
      }
      e.preventDefault();
      onClose?.();
    };
    d.addEventListener("cancel", handleCancel);
    return () => d.removeEventListener("cancel", handleCancel);
  }, [onClose, phase]);

  useEffect(() => {
    previewGen.current += 1;
    const gen = previewGen.current;
    cancelledRef.current = false;

    if (!reposKey) {
      setSelected(new Set());
      setPreviews({});
      setResults({});
      setLargeConfirmed(false);
      setPhase("preview");
      setCancelling(false);
      setPrefBusy(false);
      return undefined;
    }

    const initialSelected = new Set(list.map((r) => r.root));
    const initialPreviews = {};
    const initialResults = {};
    for (const r of list) {
      initialPreviews[r.root] = { loading: true };
      initialResults[r.root] = { status: "pending" };
    }
    setSelected(initialSelected);
    setPreviews(initialPreviews);
    setResults(initialResults);
    setLargeConfirmed(false);
    setPhase("preview");
    setCancelling(false);
    setPrefBusy(false);

    for (const r of list) {
      Promise.resolve()
        .then(() => exec("code-index", "--preview", r.root))
        .then(
          (data) => {
            if (previewGen.current !== gen) return;
            setPreviews((prev) => ({ ...prev, [r.root]: { loading: false, data } }));
          },
          (err) => {
            if (previewGen.current !== gen) return;
            setPreviews((prev) => ({ ...prev, [r.root]: { loading: false, error: String(err) } }));
          },
        );
    }

    return () => {
      previewGen.current += 1;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [reposKey, exec]);

  if (!isOpen) return <dialog ref={dialogRef} className="picker lglass sq" aria-labelledby={titleId} />;

  const selectedRepos = list.filter((r) => selected.has(r.root));
  const anySelectedLoading = selectedRepos.some((r) => previews[r.root]?.loading);
  const needsLargeConfirm = selectedRepos.some((r) => isLargePreview(previews[r.root]?.data));
  const canConfirm =
    phase === "preview" &&
    selectedRepos.length > 0 &&
    !anySelectedLoading &&
    (!needsLargeConfirm || largeConfirmed) &&
    !prefBusy;

  const toggleRepo = (root) => {
    setSelected((prev) => {
      const next = new Set(prev);
      if (next.has(root)) next.delete(root);
      else next.add(root);
      return next;
    });
  };

  const handleOfferChoice = async (choice) => {
    if (list.length !== 1 || prefBusy) return;
    const repo = list[0];
    setPrefBusy(true);
    try {
      await exec("code-index-offer", choice, repo.root);
      toast(
        choice === "later"
          ? `Deferred indexing offer for ${repo.name} for 7 days`
          : `Ignored indexing offers for ${repo.name}`,
      );
      onOfferChoice?.(repo, choice);
      onClose?.();
    } catch (e) {
      toast(String(e), "warn");
    } finally {
      setPrefBusy(false);
    }
  };

  const startIndexing = async () => {
    if (!canConfirm) return;
    cancelledRef.current = false;
    setCancelling(false);
    setPhase("running");

    const succeeded = [];
    const failed = [];
    const cancelled = [];

    for (let i = 0; i < selectedRepos.length; i++) {
      const repo = selectedRepos[i];
      if (cancelledRef.current) {
        for (let j = i; j < selectedRepos.length; j++) {
          const rest = selectedRepos[j];
          cancelled.push(rest);
          setResults((prev) => ({ ...prev, [rest.root]: { status: "cancelled" } }));
        }
        break;
      }

      setResults((prev) => ({ ...prev, [repo.root]: { status: "indexing" } }));
      try {
        await exec("code-index", repo.root);
        succeeded.push(repo);
        setResults((prev) => ({ ...prev, [repo.root]: { status: "done" } }));
      } catch (err) {
        const msg = String(err);
        failed.push({ repo, error: msg });
        setResults((prev) => ({ ...prev, [repo.root]: { status: "error", error: msg } }));
      }
    }

    onDone?.({ succeeded, failed, cancelled });

    if (failed.length === 0 && cancelled.length === 0) {
      onClose?.();
    } else {
      setPhase("summary");
    }
  };

  const requestCancel = () => {
    if (phase === "running") {
      cancelledRef.current = true;
      setCancelling(true);
    } else {
      onClose?.();
    }
  };

  const single = !isBatch ? list[0] : null;

  return (
    <dialog ref={dialogRef} className="picker lglass sq" aria-labelledby={titleId}>
      <header className="picker-head">
        <h2 id={titleId}>
          <GitFork size={15} strokeWidth={1.75} aria-hidden="true" />{" "}
          {isBatch ? `Confirm code graph indexing (${num(list.length)})` : `Build code graph for ${single.name}`}
        </h2>
        <button
          type="button"
          className="mw-btn"
          onClick={requestCancel}
          aria-label="Close"
        >
          <X size={14} strokeWidth={2} />
        </button>
      </header>

      <div className="picker-note">
        <p className="dimmed small">
          {phase === "summary"
            ? "Indexing finished with partial results. Completed repositories kept their code graphs."
            : "Review repository size before building the local symbol and call graph."}
        </p>
      </div>

      <div className="picker-list">
        <ul className="inbox-health-list">
          {list.map((repo) => {
            const pv = previews[repo.root];
            const res = results[repo.root];
            const checked = selected.has(repo.root);
            const data = pv?.data;
            const large = isLargePreview(data);

            return (
              <li key={repo.root} className="inbox-health-row">
                {isBatch && phase === "preview" && (
                  <input
                    type="checkbox"
                    checked={checked}
                    onChange={() => toggleRepo(repo.root)}
                    aria-label={`Select ${repo.name}`}
                  />
                )}
                <div className="inbox-row-name">
                  <strong>{repo.name}</strong>
                  <PathPill path={repo.root} keep={2} />
                  {pv?.loading && <span className="dimmed small">Estimating…</span>}
                  {pv?.error && (
                    <span className="warn small" role="alert">
                      Preview failed: {pv.error}
                    </span>
                  )}
                  {data && (
                    <span className="dimmed small">
                      {num(data.files)} eligible {data.files === 1 ? "file" : "files"} · {formatBytes(data.bytes)}
                    </span>
                  )}
                  {data?.truncated && (
                    <span className="policy small" role="status">
                      <AlertTriangle size={13} strokeWidth={1.75} className="warn" aria-hidden="true" />{" "}
                      Estimate truncated at {num(data.files)} files / {num(data.elapsed_ms)} ms cap.
                    </span>
                  )}
                  {!data?.truncated && large && (
                    <span className="chip">Large repository</span>
                  )}
                  {res?.status === "indexing" && <span className="dimmed small">Indexing…</span>}
                  {res?.status === "done" && (
                    <span className="ok small">
                      <CheckCircle2 size={13} strokeWidth={1.75} aria-hidden="true" /> Indexed
                    </span>
                  )}
                  {res?.status === "cancelled" && <span className="dimmed small">Cancelled</span>}
                  {res?.status === "error" && (
                    <span className="bad small" role="alert">
                      {res.error}
                    </span>
                  )}
                </div>
              </li>
            );
          })}
        </ul>
      </div>

      {phase === "preview" && needsLargeConfirm && (
        <div className="picker-note">
          <label className="policy small">
            <input
              type="checkbox"
              checked={largeConfirmed}
              onChange={(e) => setLargeConfirmed(e.target.checked)}
            />
            <span>
              Confirm indexing {selectedRepos.length === 1 ? "this large or truncated repository" : "selected large or truncated repositories"}
            </span>
          </label>
        </div>
      )}

      <footer className="picker-foot">
        {phase === "preview" && !isBatch && (
          <>
            <button
              type="button"
              className="btn"
              disabled={prefBusy}
              onClick={() => handleOfferChoice("later")}
            >
              Later
            </button>
            <button
              type="button"
              className="btn warn-btn"
              disabled={prefBusy}
              onClick={() => handleOfferChoice("ignore")}
            >
              Ignore this repo
            </button>
          </>
        )}
        <span className="picker-current" />
        {phase === "summary" ? (
          <button type="button" className="btn primary" onClick={() => onClose?.()}>
            Close
          </button>
        ) : phase === "running" ? (
          <button type="button" className="btn warn-btn" disabled={cancelling} onClick={requestCancel}>
            {cancelling ? "Cancelling…" : "Cancel remaining"}
          </button>
        ) : (
          <>
            <button type="button" className="btn" disabled={prefBusy} onClick={() => onClose?.()}>
              Cancel
            </button>
            <button type="button" className="btn primary" disabled={!canConfirm} onClick={startIndexing}>
              {isBatch ? `Index selected (${num(selectedRepos.length)})` : "Build graph"}
            </button>
          </>
        )}
      </footer>
    </dialog>
  );
}
