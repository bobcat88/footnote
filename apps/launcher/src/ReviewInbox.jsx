import { useCallback, useEffect, useId, useMemo, useRef, useState } from "react";
import {
  AlertTriangle,
  ArrowUpRight,
  BookOpen,
  Brain,
  CheckCircle2,
  ChevronRight,
  FolderOpen,
  GitFork,
  RefreshCw,
  ShieldAlert,
  Sparkles,
} from "lucide-react";
import { footnote, footnoteFresh, footnoteRecent, SUMMARY_FRESH_MS, num, openProjectFolder, openSkillFolder, shortDate } from "./data.js";
import { KindIcon } from "./Memory.jsx";
import { Diff, Provenance, skillArgs, useSkillDiffs } from "./Skills.jsx";
import { buildReviewInbox, readInbox } from "./reviewInbox.js";
import { diffKey, pendingKey } from "./skills.js";
import { PathPill, Tabs, Tip, Trash, Verdict, clip, toast, useSpotlight } from "./ui.jsx";

const nameOf = (text) => clip(String(text ?? "").split(/(?<=[.!?])\s|\n/)[0], 140);

const SKILL_KIND = {
  script: ["new script", "warn"],
  new: ["new skill", "acc"],
  rewrite: ["updated by agent", "muted"],
  edit: ["edited", "muted"],
};

/**
 * Unified Review Inbox: surfaces every item waiting on human confirmation across
 * Memory approvals, Skills diffs, Auto-docs consent prompts, and Corpus / Code Graph health.
 */
export default function ReviewInbox({ initialTab = "all", status, projects, go, refresh }) {
  const [tab, setTab] = useState(initialTab);
  const [loading, setLoading] = useState(true);
  const [refreshing, setRefreshing] = useState(false);
  const [raw, setRaw] = useState({
    review: null,
    autoDocs: null,
    options: null,
    corpora: null,
    docs: null,
    skillsList: null,
  });
  // Reads that failed on the last load, and the first error, so a failed read never passes for an empty one (#569).
  const [readFail, setReadFail] = useState({ failed: [], error: null });
  const [busyKey, setBusyKey] = useState(null);
  const [busySkill, setBusySkill] = useState(null);
  const [indexingAll, setIndexingAll] = useState(false);
  const [pruning, setPruning] = useState(false);
  const [openMemos, setOpenMemos] = useState(() => new Set());
  const [openDiffs, setOpenDiffs] = useState(() => new Set());
  const [diffCache, diffs] = useSkillDiffs();
  const latestRead = useRef(0);
  const titleId = useId();
  const rootRef = useSpotlight();

  useEffect(() => {
    setTab(initialTab);
  }, [initialTab]);

  const loadInbox = useCallback(async ({ force = false } = {}) => {
    const run = force ? footnoteFresh : (...args) => footnoteRecent(SUMMARY_FRESH_MS, ...args);
    const read = ++latestRead.current;
    diffCache.invalidate();
    if (force) setRefreshing(true);
    try {
      const { values, failed, error } = await readInbox(run);
      if (read === latestRead.current) {
        // A failed read keeps its last good value, so a failed refresh does not empty a visible queue.
        setRaw((prev) => ({ ...prev, ...values }));
        setReadFail({ failed, error });
      }
    } finally {
      if (read === latestRead.current) {
        setLoading(false);
        setRefreshing(false);
      }
    }
  }, [diffCache]);

  useEffect(() => {
    loadInbox({ force: false });
  }, [loadInbox]);

  const model = useMemo(
    () =>
      buildReviewInbox({
        ...raw,
        projects,
        status,
      }),
    [raw, projects, status],
  );

  const { counts } = model;

  useEffect(() => {
    if (loading || refreshing || busySkill) return;
    for (const item of model.skills) {
      if (openDiffs.has(pendingKey(item))) diffCache.load(item);
    }
  }, [loading, refreshing, busySkill, model.skills, openDiffs, diffCache]);

  const refreshAll = useCallback(
    async (scopes = ["status", "projects"]) => {
      await Promise.all([loadInbox({ force: true }), refresh?.(scopes, { force: true })]);
    },
    [loadInbox, refresh],
  );

  const toggleMemo = (id) => {
    setOpenMemos((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  };

  const decideMemory = async (id, verb) => {
    const key = `mem:${id}`;
    setBusyKey(key);
    try {
      await footnote(verb, String(id));
      toast(verb === "memory-restore" ? `Approved memory #${id}` : `Forgot memory #${id}`);
      await refreshAll(["status", "activity", "projects"]);
    } catch (e) {
      toast(String(e), "warn");
    } finally {
      setBusyKey(null);
    }
  };

  const toggleDiff = (key) => {
    setOpenDiffs((prev) => {
      const next = new Set(prev);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });
  };

  const decideSkill = async (verb, s) => {
    if (refreshing || busySkill) return;
    const key = pendingKey(s);
    if (verb === "approve") {
      const open = openDiffs.has(key);
      const diff = diffs.get(diffKey(s));
      if (!open || !diffCache.canApprove(s, diff)) return;
    }
    setBusySkill(key);
    diffCache.invalidate();
    try {
      await footnote(...skillArgs(verb, s));
      toast(verb === "approve" ? `Approved skill ${s.name}` : `Rejected skill changes for ${s.name}`);
    } catch (e) {
      toast(String(e), "warn");
    } finally {
      await refreshAll(["status"]).catch((e) => toast(String(e), "warn"));
      setBusySkill(null);
    }
  };

  const answerAutoDocs = async (proj, yes) => {
    const root = proj.root || proj.project;
    if (!root) return;
    const key = `auto:${root}`;
    setBusyKey(key);
    try {
      if (yes && !model.autoEnabled) {
        await footnote("config", "set", "library.auto_docs", "true");
      }
      await footnote("docs", "auto", yes ? "--yes" : "--no", root);
      toast(yes ? `Queued library docs for ${proj.name || "project"}` : `Skipped auto-docs for ${proj.name || "project"}`);
      await refreshAll(["status"]);
    } catch (e) {
      toast(String(e), "warn");
    } finally {
      setBusyKey(null);
    }
  };

  const pruneMissingCorpora = async () => {
    if (pruning) return;
    setPruning(true);
    try {
      const res = await footnote("corpora", "prune", "--missing");
      const n = Number(res?.count ?? 0);
      toast(n > 0 ? `Pruned ${num(n)} missing corpus ${n === 1 ? "folder" : "folders"}` : "No missing folders removed");
      await refreshAll(["status"]);
    } catch (e) {
      toast(String(e), "warn");
    } finally {
      setPruning(false);
    }
  };

  const removeCorpus = async (c) => {
    setBusyKey(`corpus:${c.path}`);
    try {
      await footnote("corpora", "remove", c.path);
      toast(`Removed ${c.name}`);
      await refreshAll(["status"]);
    } catch (e) {
      toast(String(e), "warn");
    } finally {
      setBusyKey(null);
    }
  };

  const indexProject = async (proj) => {
    setBusyKey(`code:${proj.root}`);
    try {
      await footnote("code-index", proj.root);
      toast(`Indexed code graph for ${proj.name}`);
      await refreshAll(["status", "projects"]);
    } catch (e) {
      toast(String(e), "warn");
    } finally {
      setBusyKey(null);
    }
  };

  const indexAllMissing = async () => {
    if (indexingAll || model.missingCodeGraphs.length === 0) return;
    setIndexingAll(true);
    try {
      let ok = 0;
      for (const proj of model.missingCodeGraphs) {
        setBusyKey(`code:${proj.root}`);
        try {
          await footnote("code-index", proj.root);
          ok += 1;
        } catch (e) {
          toast(`${proj.name}: ${String(e)}`, "warn");
        }
      }
      if (ok > 0) toast(`Built code ${ok === 1 ? "graph" : "graphs"} for ${num(ok)} ${ok === 1 ? "project" : "projects"}`);
      await refreshAll(["status", "projects"]);
    } finally {
      setBusyKey(null);
      setIndexingAll(false);
    }
  };

  const tabOptions = [
    ["all", `All (${num(counts.total)})`],
    ["memories", `Memories (${num(counts.memories)})`],
    ["skills", `Skills (${num(counts.skills)})`],
    ["autoDocs", `Auto-docs (${num(counts.autoDocs)})`],
    ["index", `Index (${num(counts.indexHealth)})`],
  ];

  const showMemories = tab === "all" ? model.memories.length > 0 || model.staleAnchorsLastRun > 0 : tab === "memories";
  const showSkills =
    tab === "all"
      ? model.skills.length > 0 || model.untrustedAgents.length > 0 || Boolean(model.skillPrereq?.needsSetup)
      : tab === "skills";
  const showAutoDocs =
    tab === "all"
      ? model.autoPrompts.length > 0 || model.quarantined.count > 0
      : tab === "autoDocs";
  const showIndex =
    tab === "all"
      ? model.missingCorpora.length > 0 || model.missingCodeGraphs.length > 0 || model.unreadableCorpora.length > 0
      : tab === "index";

  const hasVisibleContent = showMemories || showSkills || showAutoDocs || showIndex;
  const readFailed = readFail.failed.length > 0;

  return (
    <div ref={rootRef} className="body" aria-labelledby={titleId}>
      <header className="inbox-head">
        <div>
          <h1 id={titleId}>Review Inbox</h1>
          <p className="sub">
            Approve agent-proposed memories, skill edits, auto-docs requests, and workspace index actions in one place.
          </p>
        </div>
        <div className="inbox-quick" role="group" aria-label="Related review views">
          <button type="button" className="btn" onClick={() => go("memory")}>
            <Brain size={14} strokeWidth={1.75} aria-hidden="true" />
            <span>Memory</span>
            <ArrowUpRight size={13} strokeWidth={1.75} aria-hidden="true" />
          </button>
          <button type="button" className="btn" onClick={() => go("skills")}>
            <Sparkles size={14} strokeWidth={1.75} aria-hidden="true" />
            <span>Skills</span>
            <ArrowUpRight size={13} strokeWidth={1.75} aria-hidden="true" />
          </button>
          <button type="button" className="btn" onClick={() => refreshAll(["status", "projects"])} disabled={refreshing}>
            <RefreshCw size={14} strokeWidth={1.75} className={refreshing ? "spin" : undefined} aria-hidden="true" />
            <span>{refreshing ? "Refreshing…" : "Refresh"}</span>
          </button>
        </div>
      </header>

      <div className="inbox-bar">
        <Tabs value={tab} onChange={setTab} options={tabOptions} label="Review Inbox filter tabs" />
        <span className="dimmed small" aria-live="polite">
          {readFailed && counts.total === 0
            ? "Could not check"
            : counts.total === 0
            ? "All clear"
            : `${num(counts.total)} pending ${counts.total === 1 ? "decision" : "decisions"}`}
        </span>
      </div>

      {loading ? (
        <div className="inbox-skels" aria-busy="true">
          <span className="skel big" />
          <span className="skel" />
          <span className="skel" />
        </div>
      ) : (
        <>
          {readFailed && (
            <div className="inbox-error card surface sq" role="alert">
              <AlertTriangle size={18} strokeWidth={1.75} className="warn" aria-hidden="true" />
              <div>
                <strong>Some of the inbox could not be read</strong>
                <p className="dimmed small">
                  {readFail.failed.includes("review")
                    ? "Pending memories and skill changes are unknown, so this list may be incomplete."
                    : "This list may be incomplete."}{" "}
                  {readFail.error}
                </p>
              </div>
              <button type="button" className="btn" onClick={() => refreshAll(["status", "projects"])} disabled={refreshing}>
                <RefreshCw size={14} strokeWidth={1.75} className={refreshing ? "spin" : undefined} aria-hidden="true" />
                <span>{refreshing ? "Retrying…" : "Retry"}</span>
              </button>
            </div>
          )}

          {tab === "all" && !hasVisibleContent && !readFailed && (
            <div className="inbox-clear card surface sq lit" role="status">
              <CheckCircle2 size={20} strokeWidth={1.75} className="inbox-ok-ic" aria-hidden="true" />
              <div>
                <strong>Review Inbox is clear</strong>
                <p className="dimmed small">
                  No agent memories, skill changes, auto-docs prompts, missing corpora, or unindexed code graphs need your attention.
                </p>
              </div>
            </div>
          )}

          {showMemories && (
            <section className="inbox-sec" aria-labelledby="inbox-memories-h">
              <div className="inbox-sec-head">
                <h2 id="inbox-memories-h">
                  <Brain size={15} strokeWidth={1.75} aria-hidden="true" />
                  <span>Pending Memories</span>
                  {model.memories.length > 0 && <span className="chip">{num(model.memories.length)}</span>}
                </h2>
                <button type="button" className="link-btn" onClick={() => go("memory")}>
                  Open Memory →
                </button>
              </div>

              {model.staleAnchorsLastRun > 0 && (
                <p className="policy small" role="status">
                  <AlertTriangle size={14} strokeWidth={1.75} aria-hidden="true" />{" "}
                  <span>
                    {num(model.staleAnchorsLastRun)} stale memory{" "}
                    {model.staleAnchorsLastRun === 1 ? "anchor was" : "anchors were"} flagged on the last clean pass. Run{" "}
                    <code>footnote memory-clean --stale-anchors</code> to prune outdated file citations.
                  </span>
                </p>
              )}

              {model.memories.length === 0 ? (
                <p className="empty small">No global preferences waiting for memory approval.</p>
              ) : (
                <ul className="memos">
                  {model.memories.map((m) => {
                    const isOpen = openMemos.has(m.id);
                    const bodyId = `inbox-memo-${m.id}`;
                    const label = nameOf(m.text);
                    const scopeText = String(m.scope || "global");
                    return (
                      <li key={m.id} className="memo surface sq lit review" data-open={isOpen}>
                        <div className="memo-head" onClick={() => toggleMemo(m.id)}>
                          <ChevronRight size={14} strokeWidth={2} className="memo-chev" aria-hidden="true" />
                          <span className="memo-id">#{m.id}</span>
                          <KindIcon kind={m.kind} />
                          <button
                            type="button"
                            className="memo-name"
                            aria-expanded={isOpen}
                            aria-controls={bodyId}
                            onClick={(e) => {
                              e.stopPropagation();
                              toggleMemo(m.id);
                            }}
                          >
                            {label}
                          </button>
                          <Tip tip={scopeText.length > 22 ? scopeText : null}>
                            <span className="chip memo-scope">{clip(scopeText, 22)}</span>
                          </Tip>
                          <span className="memo-date">{m.observed_at || (m.ts ? shortDate(m.ts) : "")}</span>
                          <span className="memo-actions" onClick={(e) => e.stopPropagation()}>
                            <Verdict
                              what={`memory #${m.id}`}
                              busy={busyKey === `mem:${m.id}`}
                              approveTip="Approve: agents may use it"
                              rejectTip="Reject: forget it"
                              onApprove={() => decideMemory(m.id, "memory-restore")}
                              onReject={() => decideMemory(m.id, "forget")}
                            />
                          </span>
                        </div>
                        <div className="memo-body" id={bodyId} role="region" aria-label={`Memory #${m.id}`} inert={!isOpen}>
                          <div>
                            <p className="memo-text">{m.text}</p>
                            <div className="memo-meta">
                              <span>{m.kind}</span>
                              <span>{scopeText}</span>
                              {m.origin && <span>from {m.origin}</span>}
                              {m.tags.map((t) => (
                                <span key={t} className="mono">#{t}</span>
                              ))}
                            </div>
                          </div>
                        </div>
                      </li>
                    );
                  })}
                </ul>
              )}
            </section>
          )}

          {showSkills && (
            <section className="inbox-sec" aria-labelledby="inbox-skills-h">
              <div className="inbox-sec-head">
                <h2 id="inbox-skills-h">
                  <Sparkles size={15} strokeWidth={1.75} aria-hidden="true" />
                  <span>Skill Changes &amp; Safety</span>
                  {model.skills.length > 0 && <span className="chip">{num(model.skills.length)}</span>}
                </h2>
                <button type="button" className="link-btn" onClick={() => go("skills")}>
                  Open Skills →
                </button>
              </div>

              {model.untrustedAgents.length > 0 && (
                <p className="confirm" role="alert">
                  <ShieldAlert size={14} strokeWidth={1.75} aria-hidden="true" />{" "}
                  <strong>Untrusted hook configuration detected:</strong>{" "}
                  {model.untrustedAgents.map((a) => a.name).join(", ")}. Review skill scripts or run{" "}
                  <code>footnote trust</code> before trusting repository hooks.
                </p>
              )}

              {model.skillPrereq?.needsSetup && model.skillPrereq.message && (
                <p className="policy small" role="status">
                  {model.skillPrereq.message}
                </p>
              )}

              {model.skills.length === 0 ? (
                <p className="empty small">No skill scripts or edits waiting for approval.</p>
              ) : (
                <ul className="changes">
                  {model.skills.map((s) => {
                    const key = pendingKey(s);
                    const [kindLabel, kindTone] = SKILL_KIND[s.kind] ?? ["edited", "muted"];
                    const isOpen = openDiffs.has(key);
                    const diff = diffs.get(diffKey(s));
                    const diffId = `inbox-diff-${key.replace(/[^a-z0-9]/gi, "-")}`;
                    const scopeLabel = s.scope === "global" ? "every project" : `project ${s.scope}`;
                    const busy = busySkill === key;
                    return (
                      <li key={key} className={`change surface sq lit${busy ? " is-busy" : ""}`}>
                        <div className="head">
                          <span className="name">{s.name}</span>
                          <span className={`chip ${kindTone}`}>{kindLabel}</span>
                          <span className="meta">{scopeLabel}</span>
                          <Provenance s={s} includeDate />
                          <div style={{ marginLeft: "auto" }}>
                            <Verdict
                              what={s.name}
                              busy={busy || refreshing || Boolean(busySkill)}
                              approveDisabled={!isOpen || !Array.isArray(diff?.files)}
                              approveTip="Approve and apply"
                              rejectTip="Reject changes"
                              onApprove={() => decideSkill("approve", s)}
                              onReject={() => decideSkill("reject", s)}
                            />
                          </div>
                        </div>

                        {s.reason && <p className="reason">{s.reason}</p>}

                        {s.changed.length > 0 && (
                          <div className="files">
                            Changed:{" "}
                            {s.changed.map((f, idx) => (
                              <span key={f}>
                                {idx > 0 ? ", " : ""}
                                <code>{f}</code>
                              </span>
                            ))}
                          </div>
                        )}

                        <div className="inbox-actions">
                          <button
                            type="button"
                            className="btn"
                            aria-expanded={isOpen}
                            aria-controls={diffId}
                            onClick={() => toggleDiff(key)}
                          >
                            {isOpen ? "Hide diff" : "Inspect diff"}
                          </button>
                          <button
                            type="button"
                            className="btn"
                            onClick={() => openSkillFolder(s.name, s.scope).catch((e) => toast(String(e), "warn"))}
                          >
                            <FolderOpen size={13} strokeWidth={1.75} aria-hidden="true" />
                            <span>Open folder</span>
                          </button>
                        </div>

                        {isOpen && (
                          <Diff
                            id={diffId}
                            diff={diff}
                            folder={() => openSkillFolder(s.name, s.scope).catch((e) => toast(String(e), "warn"))}
                            onRefresh={refreshAll}
                          />
                        )}
                      </li>
                    );
                  })}
                </ul>
              )}
            </section>
          )}

          {showAutoDocs && (
            <section className="inbox-sec" aria-labelledby="inbox-autodocs-h">
              <div className="inbox-sec-head">
                <h2 id="inbox-autodocs-h">
                  <BookOpen size={15} strokeWidth={1.75} aria-hidden="true" />
                  <span>Auto-docs Requests</span>
                  {model.autoPrompts.length > 0 && <span className="chip">{num(model.autoPrompts.length)}</span>}
                </h2>
                <button type="button" className="link-btn" onClick={() => go("library")}>
                  Open Library →
                </button>
              </div>

              {!model.crawlerEnabled && (
                <p className="policy small" role="status">
                  Docs crawler is off (<code>library.crawler_enabled = false</code>). Enable it in Library to cache project docs.
                </p>
              )}

              {!model.autoEnabled && model.autoOffReason && (
                <p className="policy small" role="status">
                  <strong>Auto-fetch is off.</strong> {model.autoOffReason}
                </p>
              )}

              {model.quarantined.count > 0 && (
                <p className="confirm" role="status">
                  <AlertTriangle size={14} strokeWidth={1.75} aria-hidden="true" />{" "}
                  <span>
                    {num(model.quarantined.count)} quarantined doc{" "}
                    {model.quarantined.count === 1 ? "page" : "pages"} across {model.quarantined.sites.join(", ")}.
                  </span>
                </p>
              )}

              {model.autoPrompts.length === 0 ? (
                <p className="empty small">No projects waiting on auto-docs consent.</p>
              ) : (
                <ul className="changes">
                  {model.autoPrompts.map((p) => {
                    const root = p.root || p.project;
                    const busy = busyKey === `auto:${root}`;
                    return (
                      <li key={root} className={`change surface sq lit${busy ? " is-busy" : ""}`}>
                        <div className="head">
                          <span className="name">{p.name || root}</span>
                          <span className="meta">{p.title}</span>
                          <div style={{ marginLeft: "auto" }}>
                            <PathPill
                              path={root}
                              keep={2}
                              onOpen={() => openProjectFolder(root).catch((e) => toast(String(e), "warn"))}
                            />
                          </div>
                        </div>
                        {p.libsLabel && (
                          <div className="files">
                            Detected libraries: <code>{p.libsLabel}</code>
                          </div>
                        )}
                        {p.hosts.length > 0 && (
                          <div className="files">
                            Hosts to contact: <code>{p.hosts.join(", ")}</code>
                          </div>
                        )}
                        <div className="inbox-actions">
                          <button
                            type="button"
                            className="btn primary"
                            disabled={busy || !p.canApprove}
                            onClick={() => answerAutoDocs(p, true)}
                          >
                            {busy ? "Queueing…" : model.autoEnabled ? "Approve & cache docs" : "Enable & cache docs"}
                          </button>
                          <button type="button" className="btn" disabled={busy} onClick={() => answerAutoDocs(p, false)}>
                            Skip project
                          </button>
                        </div>
                      </li>
                    );
                  })}
                </ul>
              )}
            </section>
          )}

          {showIndex && (
            <section className="inbox-sec" aria-labelledby="inbox-index-h">
              <div className="inbox-sec-head">
                <h2 id="inbox-index-h">
                  <GitFork size={15} strokeWidth={1.75} aria-hidden="true" />
                  <span>Index &amp; Corpora Health</span>
                  {counts.indexHealth > 0 && <span className="chip">{num(counts.indexHealth)}</span>}
                </h2>
                <div className="inbox-sec-links">
                  <button type="button" className="link-btn" onClick={() => go("library")}>
                    Library →
                  </button>
                  <button type="button" className="link-btn" onClick={() => go("projects")}>
                    Projects →
                  </button>
                </div>
              </div>

              {model.missingCorpora.length > 0 && (
                <div className="card surface sq lit inbox-health-card">
                  <div className="inbox-sec-head">
                    <h3>Missing corpus folders ({num(model.missingCorpora.length)})</h3>
                    <button
                      type="button"
                      className="btn warn-btn"
                      disabled={pruning}
                      onClick={pruneMissingCorpora}
                    >
                      {pruning ? "Pruning…" : "Prune missing"}
                    </button>
                  </div>
                  <p className="dimmed small">
                    These folders are indexed in Footnote Library but no longer exist on disk.
                  </p>
                  <ul className="inbox-health-list">
                    {model.missingCorpora.map((c) => (
                      <li key={c.path} className="inbox-health-row">
                        <span className="inbox-row-name">{c.name}</span>
                        <PathPill path={c.path} keep={2} missing />
                        <Trash
                          what={c.name}
                          busy={busyKey === `corpus:${c.path}`}
                          onConfirm={() => removeCorpus(c)}
                        />
                      </li>
                    ))}
                  </ul>
                </div>
              )}

              {model.unreadableCorpora.length > 0 && (
                <p className="policy small" role="status">
                  {num(model.unreadableCorpora.length)} corpus{" "}
                  {model.unreadableCorpora.length === 1 ? "folder is" : "folders are"} currently unreadable (offline drive or permission denied) and will remain listed until reachable.
                </p>
              )}

              {model.missingCodeGraphs.length > 0 && (
                <div className="card surface sq lit inbox-health-card">
                  <div className="inbox-sec-head">
                    <h3>Projects without a code graph ({num(model.missingCodeGraphs.length)})</h3>
                    <button
                      type="button"
                      className="btn primary"
                      disabled={indexingAll || busyKey !== null}
                      onClick={indexAllMissing}
                    >
                      {indexingAll ? "Indexing…" : "Index all missing"}
                    </button>
                  </div>
                  <p className="dimmed small">
                    Build symbol &amp; call graphs so agents navigate callers and impact instead of grepping blind.
                  </p>
                  <ul className="inbox-health-list">
                    {model.missingCodeGraphs.map((p) => {
                      const busy = busyKey === `code:${p.root}`;
                      return (
                        <li key={p.root} className="inbox-health-row">
                          <span className="inbox-row-name">{p.name}</span>
                          <PathPill
                            path={p.root}
                            keep={2}
                            onOpen={() => openProjectFolder(p.root).catch((e) => toast(String(e), "warn"))}
                          />
                          <button
                            type="button"
                            className="btn"
                            disabled={busy || indexingAll}
                            onClick={() => indexProject(p)}
                          >
                            {busy ? "Indexing…" : "Build graph"}
                          </button>
                        </li>
                      );
                    })}
                  </ul>
                </div>
              )}

              {model.missingCorpora.length === 0 &&
                model.missingCodeGraphs.length === 0 &&
                model.unreadableCorpora.length === 0 && (
                  <p className="empty small">All document corpora exist on disk and every local project has a code graph.</p>
                )}
            </section>
          )}
        </>
      )}
    </div>
  );
}
