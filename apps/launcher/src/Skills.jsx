import { useCallback, useEffect, useRef, useState } from "react";
import { RefreshCw } from "lucide-react";
import {
  REFRESH_DOMAINS,
  footnote,
  invalidateCache,
  latestOnly,
  num,
  openReceipt,
  openSkillFolder,
  shortDate,
} from "./data.js";
import {
  busyState,
  formatProvenance,
  gateFor,
  keepDiffs,
  otherRevisionNote,
  pendingKey,
  recheck,
  reloadingDiff,
  resolveSelectedKey,
  shouldUseSplitLayout,
  skillsPrereqState,
  storeDiff,
} from "./skills.js";
import { Switch, Tip, Verdict, toast } from "./ui.jsx";

// Skills: whether agents may change the skills they use (`memory.skill_rewrite`, #457), whether prompts suggest
// indexed skills (`memory.skills`, #126), and the changes to skill scripts that wait for the user.
// Each toggle's gain and cost are the engine's own catalogue text (`footnote options`), never a copy here.

const OPTION = "memory.skill_rewrite";
const SUGGEST_OPTION = "memory.skills";
const NAME = "Agents may change skills";

/** The screen's reads, again after each of its own actions (`round`) and on the launcher's Refresh (`reload`, #298). */
function useReads(round, reload) {
  const [state, setState] = useState({ loading: true });
  useEffect(() => {
    let live = true;
    setState((s) => ({ ...s, loading: true }));
    Promise.all([
      footnote("options"),
      footnote("memory-review"),
      footnote("skills", "list").catch(() => ({ themes: [], detected: [] })),
    ]).then(
      ([options, review, skillsList]) =>
        live &&
        setState({
          option: options.options.find((o) => o.key === OPTION),
          skillsOpt: options.options.find((o) => o.key === SUGGEST_OPTION),
          pending: review.skills_pending ?? [],
          skillsList,
        }),
      (error) => live && setState({ error: String(error) }),
    );
    return () => { live = false; };
  }, [round, reload]);
  return state;
}

/** Tracks whether the Skills workspace container is wide enough for the side-by-side list + diff workbench (#59). */
function useSplitLayout() {
  const [node, setNode] = useState(null);
  const [split, setSplit] = useState(() =>
    typeof window !== "undefined" ? shouldUseSplitLayout(window.innerWidth - 260) : false,
  );
  useEffect(() => {
    if (!node) return undefined;
    const update = () => setSplit(shouldUseSplitLayout(node.clientWidth));
    update();
    if (typeof ResizeObserver === "undefined") {
      addEventListener("resize", update);
      return () => removeEventListener("resize", update);
    }
    const ro = new ResizeObserver(update);
    ro.observe(node);
    return () => ro.disconnect();
  }, [node]);
  return [setNode, split];
}

/** A measurement report in this repository, which the window can open on the project's site. */
const RECEIPT = /^BENCHMARKS\.md(?:#[a-z0-9-]+)?$/;

/** Catalogue text, with its `command` spans shown as code (a measurement report opens), ending with one full stop. */
const Text = ({ children }) =>
  String(children)
    .replace(/\.?$/, ".")
    .split("`")
    .map((part, i) =>
      i % 2 === 0 ? part
      : RECEIPT.test(part) ? (
        <button key={i} type="button" className="receipt" onClick={() => openReceipt(part)}
          aria-label={`Open the measurement ${part.split("/").pop()}`}>
          the measurement <span aria-hidden="true">↗</span>
        </button>
      ) : <code key={i} className="mono">{part}</code>);

const Failed = ({ error }) => (
  <p className="empty warn" role="alert">{error === "ENGINE_MISSING" ? "The Footnote engine was not found." : error}</p>
);

/** The screen's shape while it reads: the option card, the heading and one change. */
const Loading = () => (
  <div className="body skills" aria-busy="true">
    <span className="sr-only" role="status">Reading skills…</span>
    <div className="card setting skel-card">
      <span className="skel w30" />
      <div className="setting-body">
        <div className="skel-col">
          {["w70", "w70", "w40"].map((w, i) => <span key={i} className={`skel prose ${w}`} />)}
        </div>
        <div className="skel-col">
          {["w70", "w70", "w40"].map((w, i) => <span key={i} className={`skel prose ${w}`} />)}
        </div>
      </div>
    </div>
    <div className="group">
      <span className="skel line w30" />
      <span className="skel-para"><span className="skel w70" /><span className="skel w40" /></span>
      <div className="change skel-card"><span className="skel w30" /><span className="skel" /></div>
    </div>
  </div>
);

export default function Skills({ onChange, reload }) {
  const [round, setRound] = useState(0);
  const { option, skillsOpt, pending, skillsList, error, loading } = useReads(round, reload);
  const [bodyRef, split] = useSplitLayout();
  const prereq = skillsPrereqState({ rewriteOpt: option, skillsOpt, skillsList });
  const reread = () => {
    setRound((r) => r + 1);
    onChange?.();
  };
  if (error) return <div className="body skills" ref={bodyRef}><Failed error={error} /></div>;
  if (loading && !option && !pending) return <Loading />;
  return (
    <div className={`body skills${split ? " is-wide" : ""}`} ref={bodyRef}>
      {option ? <Rewrite option={option} done={reread} /> : (
        <p className="empty">This engine cannot let agents change skills. Update Footnote to get it.</p>
      )}
      {skillsOpt && (
        <SuggestionsCard skillsOpt={skillsOpt} prereq={prereq} done={reread} />
      )}
      <section className="group" aria-labelledby="pending-title">
        <h2 id="pending-title" className="heading" tabIndex={-1}>
          Changes waiting for you{pending?.length ? <span className="count">{pending.length}</span> : null}
          {pending?.length > 0 && option && option.value !== true && (
            <span className="note">proposed while agents could change skills</span>
          )}
        </h2>
        <Pending list={pending} option={option} done={reread} split={split} reading={loading} />
      </section>
    </div>
  );
}

/** Suggest indexed skills on prompts (`memory.skills`) and sync local agent skill folders (#126). */
function SuggestionsCard({ skillsOpt, prereq, done }) {
  const on = skillsOpt.value === true;
  const [busy, setBusy] = useState(false);
  const [syncing, setSyncing] = useState(false);
  const [error, setError] = useState(null);

  const toggle = async (next) => {
    setBusy(true);
    setError(null);
    try {
      await footnote("config", "set", SUGGEST_OPTION, String(next));
      done();
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  const syncFolders = async () => {
    setSyncing(true);
    setError(null);
    try {
      const res = await footnote("skills", "sync");
      const count = Array.isArray(res?.themes)
        ? res.themes.reduce((acc, t) => acc + Number(t?.skills ?? 0), 0)
        : 0;
      toast(count > 0 ? `Indexed ${num(count)} skills across ${num(res?.themes?.length ?? 0)} themes.` : "No local skill folders found to index.");
      done();
    } catch (e) {
      setError(String(e));
    } finally {
      setSyncing(false);
    }
  };

  const fixSetup = async () => {
    setSyncing(true);
    setError(null);
    try {
      if (prereq.missingSuggestions && !prereq.skillsLocked) {
        await footnote("config", "set", SUGGEST_OPTION, "true");
      }
      if (prereq.missingThemes) {
        await footnote("skills", "sync");
      }
      toast("Skill suggestions and local folders synced.");
      done();
    } catch (e) {
      setError(String(e));
    } finally {
      setSyncing(false);
    }
  };

  const detectedCount = prereq.detected.length;
  const syncTip = syncing
    ? "Indexing local skill folders…"
    : detectedCount > 0
      ? `Refresh ${num(detectedCount)} detected local skill folder${detectedCount === 1 ? "" : "s"}`
      : "Scan and index local skill folders (~/.claude, ~/.codex, ~/.agents, Antigravity)";

  return (
    <section className="card setting" aria-labelledby="suggest-title">
      <div className="title">
        <h2 id="suggest-title">Prompt skill suggestions</h2>
        {skillsOpt.locked ? (
          <span className="locked">
            <svg aria-hidden="true" width="12" height="12" viewBox="0 0 12 12"><rect x="2" y="5.5" width="8" height="5.5" rx="1.5" fill="currentColor" /><path d="M4 5.5V4a2 2 0 0 1 4 0v1.5" fill="none" stroke="currentColor" strokeWidth="1.3" /></svg>
            {on ? "On" : "Off"}, set by your company
          </span>
        ) : (
          <span className="toggle">
            <Switch
              on={on}
              busy={busy || syncing}
              label="Prompt skill suggestions"
              onChange={toggle}
            />
            <span className="toggle-state" aria-hidden="true">{on ? "On" : "Off"}</span>
          </span>
        )}
        <div className="skills-sync-wrap">
          <Tip tip={syncTip}>
            <button
              type="button"
              className={`stat skills-sync-stat${syncing ? " busy" : ""}`}
              aria-label="Sync local skill folders"
              disabled={busy || syncing}
              onClick={syncFolders}
            >
              <span className="stat-ic" aria-hidden="true">
                <RefreshCw size={12} strokeWidth={2} className="skills-sync-ic" />
              </span>
              <span>{prereq.themes.length > 0 ? `${num(prereq.totalIndexedSkills)} indexed` : "Sync folders"}</span>
            </button>
          </Tip>
        </div>
      </div>

      {skillsOpt.locked && skillsOpt.reason && (
        <p className="policy"><strong>Your company's policy:</strong> <Text>{skillsOpt.reason}</Text></p>
      )}

      {prereq.needsSetup && (
        <div className="skills-prereq" role="status">
          <p className="copy"><strong>Why rewrites haven't fired:</strong> <Text>{prereq.message}</Text></p>
          {(!prereq.skillsLocked || prereq.missingThemes) && (
            <div className="actions">
              <button type="button" className="btn primary" disabled={busy || syncing} onClick={fixSetup}>
                {prereq.actionLabel}
              </button>
            </div>
          )}
        </div>
      )}

      <div className="skills-themes" aria-label="Indexed skill themes">
        {prereq.themes.length > 0 ? (
          prereq.themes.map((t) => (
            <span key={t.theme} className="theme-chip mono">
              {t.theme} · {num(t.skills)}
            </span>
          ))
        ) : (
          <span className="dimmed small">
            No themes indexed yet
            {prereq.unindexedDetectedCount > 0 ? ` (${num(prereq.unindexedDetectedCount)} skills found locally)` : "."}
          </span>
        )}
      </div>

      <div className="setting-body">
        <p className="copy"><Text>{skillsOpt.gain}</Text></p>
      </div>
      {error && <p className="copy warn" role="alert">{error}</p>}
    </section>
  );
}

/** The switch. Turning it on asks once, with the cost; turning it off is immediate. A company policy can lock it. */
function Rewrite({ option, done }) {
  const on = option.value === true;
  const [asking, setAsking] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState(null);
  const toggle = useRef(null);
  const cancel = () => {
    setAsking(false);
    requestAnimationFrame(() => toggle.current?.focus());
  };
  const set = async (value) => {
    setBusy(true);
    setError(null);
    try {
      await footnote("config", "set", OPTION, String(value));
      setAsking(false);
      done();
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };
  return (
    <section className="card setting" aria-labelledby="rewrite-title">
      <div className="title">
        <h2 id="rewrite-title">{NAME}</h2>
        {option.locked ? (
          <span className="locked">
            <svg aria-hidden="true" width="12" height="12" viewBox="0 0 12 12"><rect x="2" y="5.5" width="8" height="5.5" rx="1.5" fill="currentColor" /><path d="M4 5.5V4a2 2 0 0 1 4 0v1.5" fill="none" stroke="currentColor" strokeWidth="1.3" /></svg>
            {on ? "On" : "Off"}, set by your company
          </span>
        ) : (
          <span className="toggle">
            <button ref={toggle} type="button" role="switch" aria-checked={on} aria-labelledby="rewrite-title" className="switch"
              disabled={busy || asking} onClick={() => (on ? set(false) : setAsking(true))}>
              <span aria-hidden="true" />
            </button>
            <span className="toggle-state" aria-hidden="true">{on ? "On" : "Off"}</span>
          </span>
        )}
      </div>
      {option.locked && option.reason && (
        <p className="policy"><strong>Your company's policy:</strong> <Text>{option.reason}</Text></p>
      )}
      <div className="setting-body">
        <p className="copy"><Text>{option.gain}</Text></p>
        <p className="copy cost"><strong>Cost.</strong> <Text>{option.cost}</Text></p>
      </div>
      {asking && (
        <div className="confirm" role="group" aria-labelledby="confirm-title" aria-describedby="confirm-cost"
          onKeyDown={(e) => e.key === "Escape" && cancel()}>
          <p id="confirm-title"><strong>Let agents change skills?</strong></p>
          <p id="confirm-cost">
            Each change request costs one more agent turn (the cost above), at most once a session and only after a skill's script fails. You can
            turn this off here at any time.
          </p>
          <div className="actions">
            <button type="button" className="btn primary" disabled={busy} onClick={() => set(true)} autoFocus>
              Turn on
            </button>
            <button type="button" className="btn" disabled={busy} onClick={cancel}>Cancel</button>
          </div>
        </div>
      )}
      {error && <p className="copy warn" role="alert">{error}</p>}
    </section>
  );
}

/** What fills an empty list depends on whether agents can propose changes at all. */
function nothing(option) {
  if (option?.locked && option.value !== true) return "Your company keeps this off, so no agent change can arrive here.";
  if (option && option.value !== true) return "No change is waiting. Once agents may change skills, a change to a skill's scripts waits here for you.";
  return "No change is waiting. When an agent changes a skill's scripts, the change waits here until you approve or reject it.";
}

const args = (verb, s) => ["skills", verb, s.name, ...(s.scope === "global" ? [] : ["--project", s.scope])];

/** Specific revision provenance when recorded, falling back gracefully for older revisions. */
export function Provenance({ s, includeDate = false }) {
  const prov = formatProvenance(s);
  const date = includeDate && s.at ? shortDate(s.at.slice(0, 10)) : null;
  if (!prov.hasSpecific) {
    return (
      <p className="prov">
        <span>Proposed by an agent{date ? ` on ${date}` : ""}</span>
      </p>
    );
  }
  return (
    <p className="prov" aria-label={`${prov.summary}${date ? ` on ${date}` : ""}`}>
      <span>Proposed by <strong>{prov.proposedBy}</strong></span>
      {prov.model && <span className="prov-chip mono">{prov.model}</span>}
      {prov.shortSession && (
        <Tip tip={<span className="mono">Session {prov.session}</span>}>
          <span className="prov-chip mono" tabIndex={0}>session {prov.shortSession}</span>
        </Tip>
      )}
      {date && <span className="prov-date">· {date}</span>}
    </p>
  );
}

/** Agents' changes to skill scripts, held until the user serves or refuses each one. */
function Pending({ list, option, done, split, reading }) {
  const [busy, setBusy] = useState(null); // { key, verb } | null
  const inFlight = useRef(false);
  const [error, setError] = useState(null);
  const [selectedKey, setSelectedKey] = useState(null);
  const [openInline, setOpenInline] = useState(() => new Set());
  const [diffs, setDiffs] = useState({});
  const fetched = useRef(new Set());
  const listed = useRef(new Set());
  // One order of reads per change's diff (the initializer runs once): only the newest answer is kept (#298).
  const [diffTurn] = useState(latestOnly);

  const activeKey = resolveSelectedKey(list, selectedKey);
  const selectedItem = list?.find((s) => pendingKey(s) === activeKey) ?? null;

  const ensureDiff = useCallback((s) => {
    if (!s) return;
    const key = pendingKey(s);
    if (fetched.current.has(key)) return;
    fetched.current.add(key);
    const isLatest = diffTurn(key);
    setDiffs((prev) => reloadingDiff(prev, key));
    footnote(...args("diff", s)).then(
      (res) => isLatest() && setDiffs((prev) => storeDiff(prev, listed.current, key, res)),
      (err) => {
        if (!isLatest()) return;
        // Not kept as read, so it is tried again: on the next open or selection, and for the selected change on the
        // next read of the list (#298).
        fetched.current.delete(key);
        setDiffs((prev) => storeDiff(prev, listed.current, key, { error: String(err) }));
      },
    );
  }, [diffTurn]);

  // A settled or replaced change keeps no cached diff: only the changes listed now do (#298). Before the effect below,
  // so `listed` is current when a diff is first asked for.
  useEffect(() => {
    const keys = new Set((list ?? []).map(pendingKey));
    listed.current = keys;
    for (const key of fetched.current) if (!keys.has(key)) fetched.current.delete(key);
    setDiffs((prev) => keepDiffs(prev, keys));
  }, [list]);

  useEffect(() => {
    if (split && selectedItem) ensureDiff(selectedItem);
  }, [split, selectedItem, ensureDiff]);

  if (!list) return null;
  if (list.length === 0) return <p className="empty"><span>{nothing(option)}</span></p>;

  const toggleInline = (s) => {
    const key = pendingKey(s);
    setOpenInline((prev) => {
      const next = new Set(prev);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });
    ensureDiff(s);
  };

  const selectItem = (s) => {
    const key = pendingKey(s);
    setSelectedKey(key);
    ensureDiff(s);
  };

  const act = async (verb, s) => {
    if (inFlight.current) return;
    const key = pendingKey(s);
    inFlight.current = true;
    setBusy({ key, verb });
    setError(null);
    try {
      // Just before sending: the engine serves whatever is pending, so it must still be the revision shown (#298).
      const isLatest = diffTurn(key);
      const fresh = await footnote(...args("diff", s)).catch((e) => ({ error: String(e) }));
      const check = recheck(s, fresh);
      if (!check.send) {
        if (!fresh.error && isLatest()) setDiffs((prev) => storeDiff(prev, listed.current, key, fresh));
        setError(check.note);
        // The list is read again past the cache: nothing else invalidated `memory-review` (#298).
        invalidateCache(REFRESH_DOMAINS);
        done();
        return;
      }
      await footnote(...args(verb, s));
      done();
      requestAnimationFrame(() => {
        if (!document.activeElement || document.activeElement === document.body) {
          document.getElementById("pending-title")?.focus();
        }
      });
    } catch (e) {
      setError(`${s.name}: ${e}`);
    } finally {
      inFlight.current = false;
      setBusy(null);
    }
  };

  const cards = (
    <ul className="changes">
      {list.map((s) => {
        const key = pendingKey(s);
        return (
          <Change
            key={key}
            s={s}
            split={split}
            selected={split && key === activeKey}
            open={!split && openInline.has(key)}
            diff={diffs[key] ?? null}
            busy={busy}
            reading={reading}
            onSelect={() => selectItem(s)}
            onToggleInline={() => toggleInline(s)}
            onRetry={() => ensureDiff(s)}
            act={act}
          />
        );
      })}
    </ul>
  );

  return (
    <>
      <p className="copy">
        Approving serves the change to every later session in its scope. Read what it changes first: Footnote never runs a
        skill's scripts itself.
      </p>
      {split ? (
        <div className="skills-split">
          {cards}
          {selectedItem && (
            <DetailPane
              s={selectedItem}
              diff={diffs[pendingKey(selectedItem)] ?? null}
              busy={busy}
              reading={reading}
              onRetry={() => ensureDiff(selectedItem)}
              act={act}
            />
          )}
        </div>
      ) : cards}
      {error && <p className="empty warn" role="alert">{error}</p>}
    </>
  );
}

/** One pending change: why, what, provenance, the diff on demand (or in the split pane), and the decision. */
function Change({ s, split, selected, open, diff, busy, reading, onSelect, onToggleInline, onRetry, act }) {
  const key = pendingKey(s);
  const [note, setNote] = useState(null);
  const bs = busyState(busy, s, reading);
  const gate = gateFor(s, diff, { layout: split ? "wide" : "narrow", open, selected });
  const folder = () => openSkillFolder(s.name, s.scope).catch((e) => setNote(String(e)));
  const id = `diff-${key.replace(/[^a-z0-9]/gi, "-")}`;
  const scopeLabel = s.scope === "global" ? "every project" : `project ${s.scope}`;

  return (
    <li
      className={`change${selected ? " is-selected" : ""}${bs.isItemBusy ? " is-busy" : ""}`}
      aria-busy={bs.isItemBusy || undefined}
      onClick={split ? (e) => { if (!e.target.closest("button")) onSelect(); } : undefined}
    >
      <div className="head">
        <span className="mono name">{s.name}</span>
        <span className="meta">
          {scopeLabel} · revision {s.revision}
          {s.at && <> · {shortDate(s.at.slice(0, 10))}</>}
        </span>
      </div>
      <Provenance s={s} />
      <p className="reason">{s.reason}</p>
      <p className="files">Changes {(s.changed ?? []).map((f, i) => <code key={f} className="mono">{i ? `, ${f}` : f}</code>)}</p>
      {!split && open && <Diff id={id} diff={diff} revision={s.revision} folder={folder} retry={onRetry} />}
      {note && <p className="warn" role="alert">{note}</p>}
      <div className="actions">
        {split ? (
          <button
            type="button"
            className={`btn wide${selected ? " primary" : ""}`}
            aria-pressed={selected}
            aria-controls="skills-detail-diff"
            onClick={onSelect}
            aria-label={`${selected ? "Inspecting" : "Inspect"} the changes to ${s.name}`}
          >
            {selected ? "Inspecting diff" : "Inspect diff"}
          </button>
        ) : (
          <button
            type="button"
            className="btn wide"
            aria-expanded={open}
            aria-controls={id}
            onClick={onToggleInline}
            aria-label={`${open ? "Hide" : "Show"} the changes to ${s.name}`}
          >
            {open ? "Hide the changes" : "Show the changes"}
          </button>
        )}
        <button type="button" className="btn" onClick={folder} title={s.files} aria-label={`Open folder of ${s.name}`}>
          Open folder
        </button>
        <span className="gap" />
        {bs.statusText && (
          <span className="busy-status" role="status" aria-live="polite">
            <RefreshCw size={12} strokeWidth={2} className="spin" aria-hidden="true" />
            {bs.statusText}
          </span>
        )}
        <Verdict
          what={`the change to ${s.name}`}
          busy={bs.isAnyBusy}
          blocked={gate.reason}
          active={bs.activeVerb}
          approveTip="Approve: serve this change"
          rejectTip="Reject: refuse this change"
          onApprove={() => act("approve", s)}
          onReject={() => act("reject", s)}
        />
      </div>
    </li>
  );
}

/** Right-hand sticky diff pane on wide viewports (`>= 1020px` container). */
function DetailPane({ s, diff, busy, reading, onRetry, act }) {
  const [note, setNote] = useState(null);
  const bs = busyState(busy, s, reading);
  const gate = gateFor(s, diff, { layout: "pane" });
  const folder = () => openSkillFolder(s.name, s.scope).catch((e) => setNote(String(e)));
  const scopeLabel = s.scope === "global" ? "every project" : `project ${s.scope}`;

  return (
    <aside className={`card skills-detail${bs.isItemBusy ? " is-busy" : ""}`} aria-label={`Diff for ${s.name}`} aria-busy={bs.isItemBusy || undefined}>
      <div className="skills-detail-head">
        <div className="skills-detail-id">
          <h3 className="skills-detail-title">
            <span className="mono name">{s.name}</span>
            <span className="meta">
              {scopeLabel} · revision {s.revision}
              {s.at && <> · {shortDate(s.at.slice(0, 10))}</>}
            </span>
          </h3>
          <Provenance s={s} />
        </div>
        <div className="skills-detail-actions">
          {bs.statusText && (
            <span className="busy-status" role="status" aria-live="polite">
              <RefreshCw size={12} strokeWidth={2} className="spin" aria-hidden="true" />
              {bs.statusText}
            </span>
          )}
          <button type="button" className="btn" onClick={folder} title={s.files} aria-label={`Open folder of ${s.name}`}>
            Open folder
          </button>
          <Verdict
            what={`the change to ${s.name}`}
            busy={bs.isAnyBusy}
            blocked={gate.reason}
            active={bs.activeVerb}
            approveTip="Approve: serve this change"
            rejectTip="Reject: refuse this change"
            onApprove={() => act("approve", s)}
            onReject={() => act("reject", s)}
          />
        </div>
      </div>
      <p className="skills-detail-reason">{s.reason}</p>
      {note && <p className="warn" role="alert">{note}</p>}
      <Diff id="skills-detail-diff" diff={diff} revision={s.revision} folder={folder} retry={onRetry} />
    </aside>
  );
}

/** The line diff of each changed file: removed lines marked −, added lines +, folded runs of unchanged lines ….
 * `revision`: the change's, so a diff of another revision says so above it (#298). */
export function Diff({ id, diff, revision, folder, retry }) {
  if (!diff) return <div id={id} className="diff" aria-busy="true"><span className="skel" /></div>;
  if (diff.error) {
    return (
      <p id={id} className="warn" role="alert">
        {diff.error}
        {retry && <> <button type="button" className="link-btn" onClick={retry}>Try again</button></>}
      </p>
    );
  }
  return (
    <div id={id} className="diff">
      {diff.revision !== revision && <p className="warn" role="status">{otherRevisionNote(diff, revision)}.</p>}
      {diff.files.map((f) => <File key={f.file} f={f} folder={folder} />)}
    </div>
  );
}

const MARK = { "-": "−", "+": "+", " ": " " };

/** One line of a diff: both line numbers, the mark, the text. */
const Line = ({ l, from }) => (
  <span className={{ "-": "del", "+": "add" }[l.op] ?? ""} {...(from !== undefined && { "data-from": from, tabIndex: -1 })}>
    <i aria-hidden="true">{l.old ?? ""}</i>
    <i aria-hidden="true">{l.new ?? ""}</i>
    <b aria-hidden="true">{MARK[l.op] ?? " "}</b>
    <span className="t">
      {l.op === "-" && <span className="sr-only">removed: </span>}
      {l.op === "+" && <span className="sr-only">added: </span>}
      {l.text}{"\n"}
    </span>
  </span>
);

/** A changed file. A folded run of unchanged lines opens in place when the engine sent its lines. */
function File({ f, folder }) {
  const [unfolded, setUnfolded] = useState(() => new Set());
  const pre = useRef(null);
  // Unfolding removes the button that had focus: hand focus to the first revealed line.
  const unfold = (i) => {
    setUnfolded((s) => new Set(s).add(i));
    requestAnimationFrame(() => pre.current?.querySelector(`[data-from="${i}"]`)?.focus());
  };
  return (
    <figure>
      <figcaption><code className="mono">{f.file}</code> · {f.status}</figcaption>
      {f.note ? <p>{f.note}</p> : (
        <pre className="mono" ref={pre}>
          {f.lines.map((l, i) =>
            l.op !== "…" ? <Line key={i} l={l} />
            : unfolded.has(i) ? l.lines.map((h, j) => <Line key={`${i}.${j}`} l={h} from={j === 0 ? i : undefined} />)
            : (
              <span key={i} className="fold">
                {/* A run over the engine's cap comes without its lines: the folder has them. */}
                <button type="button" onClick={() => (l.lines ? unfold(i) : folder())}>
                  <span aria-hidden="true">⋯</span> {l.lines ? `Show ${l.text}` : `${l.text.replace(/ \(.*\)$/, "")}: open the folder`}{"\n"}
                </button>
              </span>
            ),
          )}
        </pre>
      )}
    </figure>
  );
}
