import "./skills.css";
import { useEffect, useRef, useState, useSyncExternalStore } from "react";
import { RefreshCw } from "lucide-react";
import { footnote, footnoteFresh, num, openReceipt, openSkillFolder, shortDate } from "./data.js";
import {
  busyState,
  createSkillDiffCache,
  diffKey,
  formatProvenance,
  pendingKey,
  resolveSelectedKey,
  shouldUseSplitLayout,
  skillsPrereqState,
  suggestionSwitchProps,
} from "./skills.js";
import { Failed, Switch, Tip, Verdict, toast } from "./ui.jsx";

// Skills: whether agents may change the skills they use (`memory.skill_rewrite`, #457), whether prompts suggest
// indexed skills (`memory.skills`, #126), and the changes to skill scripts that wait for the user.
// Each toggle's gain and cost are the engine's own catalogue text (`footnote options`), never a copy here.

const OPTION = "memory.skill_rewrite";
const SUGGEST_OPTION = "memory.skills";
const NAME = "Agents may change skills";

function useReads(round, run = footnote, runFresh = footnoteFresh) {
  const [state, setState] = useState({});
  useEffect(() => {
    let live = true;
    Promise.all([
      run("options"),
      (round ? runFresh : run)("memory-review"),
      run("skills", "list").catch((error) => ({ error: String(error) })),
    ]).then(
      ([options, review, skillsList]) =>
        live &&
        setState({
          round,
          option: options.options.find((o) => o.key === OPTION),
          skillsOpt: options.options.find((o) => o.key === SUGGEST_OPTION),
          pending: review.skills_pending ?? [],
          skillsList,
        }),
      (error) => live && setState({ round, error: String(error) }),
    );
    return () => { live = false; };
  }, [round, run, runFresh]);
  return { ...state, loading: state.round !== round };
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

export default function Skills({
  onChange,
  run = footnote,
  runFresh = footnoteFresh,
  formatNum = num,
} = {}) {
  const [round, setRound] = useState(0);
  const { option, skillsOpt, pending, skillsList, error, loading } = useReads(round, run, runFresh);
  const [diffCache, diffs] = useSkillDiffs(run);
  const [bodyRef, split] = useSplitLayout();
  const prereq = skillsPrereqState({ rewriteOpt: option, skillsOpt, skillsList });
  const reread = () => {
    diffCache.invalidate();
    setRound((r) => r + 1);
    onChange?.();
  };
  if (error) return <div className="body skills" ref={bodyRef}><Failed error={error} /></div>;
  if (loading && !option && !pending) return <Loading />;
  return (
    <div className={`body skills${split ? " is-wide" : ""}`} ref={bodyRef}>
      {option ? <Rewrite option={option} done={reread} run={run} /> : (
        <p className="empty">This engine cannot let agents change skills. Update Footnote to get it.</p>
      )}
      {skillsOpt && (
        <SuggestionsCard skillsOpt={skillsOpt} prereq={prereq} listError={skillsList?.error} done={reread} run={run} formatNum={formatNum} />
      )}
      <section className="group" aria-labelledby="pending-title">
        <h2 id="pending-title" className="heading" tabIndex={-1}>
          Changes waiting for you{pending?.length ? <span className="count">{pending.length}</span> : null}
          {pending?.length > 0 && option && option.value !== true && (
            <span className="note">proposed while agents could change skills</span>
          )}
        </h2>
        <Pending list={pending} option={option} done={reread} split={split} loading={loading} diffCache={diffCache} diffs={diffs} run={run} />
      </section>
    </div>
  );
}

/** Suggest indexed skills on prompts (`memory.skills`) and sync local agent skill folders (#126). */
function SuggestionsCard({ skillsOpt, prereq, listError, done, run = footnote, formatNum = num }) {
  const on = skillsOpt.value === true;
  const [busy, setBusy] = useState(false);
  const [syncing, setSyncing] = useState(false);
  const [error, setError] = useState(null);

  const toggle = async (next) => {
    setBusy(true);
    setError(null);
    try {
      await run("config", "set", SUGGEST_OPTION, String(next));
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
      const res = await run("skills", "sync");
      const count = Array.isArray(res?.themes)
        ? res.themes.reduce((acc, t) => acc + Number(t?.skills ?? 0), 0)
        : 0;
      toast(count > 0 ? `Indexed ${formatNum(count)} skills across ${formatNum(res?.themes?.length ?? 0)} themes.` : "No local skill folders found to index.");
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
    let changed = false;
    try {
      if (prereq.missingSuggestions && !prereq.skillsLocked) {
        await run("config", "set", SUGGEST_OPTION, "true");
        changed = true;
      }
      if (prereq.missingThemes) {
        await run("skills", "sync");
        changed = true;
      }
      toast("Skill suggestions and local folders synced.");
    } catch (e) {
      setError(String(e));
    } finally {
      if (changed) done();
      setSyncing(false);
    }
  };

  const detectedCount = prereq.detected.length;
  const syncTip = syncing
    ? "Indexing local skill folders…"
    : detectedCount > 0
      ? `Refresh ${formatNum(detectedCount)} detected local skill folder${detectedCount === 1 ? "" : "s"}`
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
            <Switch {...suggestionSwitchProps({ on, busy, syncing, request: toggle })} />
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
              <span>{prereq.themes.length > 0 ? `${formatNum(prereq.totalIndexedSkills)} indexed` : "Sync folders"}</span>
            </button>
          </Tip>
        </div>
      </div>

      {skillsOpt.locked && skillsOpt.reason && (
        <p className="policy"><strong>Your company's policy:</strong> <Text>{skillsOpt.reason}</Text></p>
      )}

      {prereq.needsSetup && !listError && (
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
        {listError ? (
          <span className="warn small" role="alert">Indexed themes could not be read: {listError}</span>
        ) : prereq.themes.length > 0 ? (
          prereq.themes.map((t) => (
            <span key={t.theme} className="theme-chip mono">
              {t.theme} · {formatNum(t.skills)}
            </span>
          ))
        ) : (
          <span className="dimmed small">
            No themes indexed yet
            {prereq.unindexedDetectedCount > 0 ? ` (${formatNum(prereq.unindexedDetectedCount)} skills found locally)` : "."}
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
function Rewrite({ option, done, run = footnote }) {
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
      await run("config", "set", OPTION, String(value));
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

export const skillArgs = (verb, s) => ["skills", verb, s.name, ...(s.scope === "global" ? [] : ["--project", s.scope])];

export function useSkillDiffs(run = footnote) {
  const [cache] = useState(() => createSkillDiffCache((item) => run(...skillArgs("diff", item))));
  const diffs = useSyncExternalStore(cache.subscribe, cache.snapshot);
  return [cache, diffs];
}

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
function Pending({ list, option, done, split, loading, diffCache, diffs, run = footnote }) {
  const [busy, setBusy] = useState(null); // { key, verb } | null
  const inFlight = useRef(false);
  const [error, setError] = useState(null);
  const [selectedKey, setSelectedKey] = useState(null);
  const [openInline, setOpenInline] = useState(() => new Set());
  const activeKey = resolveSelectedKey(list, selectedKey);
  const selectedItem = list?.find((s) => pendingKey(s) === activeKey) ?? null;

  useEffect(() => {
    if (loading || busy) return;
    if (split) {
      if (selectedItem) diffCache.load(selectedItem);
    } else {
      for (const item of list ?? []) {
        if (openInline.has(pendingKey(item))) diffCache.load(item);
      }
    }
  }, [loading, busy, split, selectedItem, list, openInline, diffCache]);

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
  };

  const act = async (verb, s) => {
    if (inFlight.current || loading) return;
    const key = pendingKey(s);
    if (verb === "approve") {
      const open = split ? key === activeKey : openInline.has(key);
      const diff = diffs.get(diffKey(s));
      if (!open || !diffCache.canApprove(s, diff)) return;
    }
    inFlight.current = true;
    setBusy({ key, verb });
    setError(null);
    diffCache.invalidate();
    try {
      await run(...skillArgs(verb, s));
      requestAnimationFrame(() => {
        if (!document.activeElement || document.activeElement === document.body) {
          document.getElementById("pending-title")?.focus();
        }
      });
    } catch (e) {
      setError(`${s.name}: ${e}`);
    } finally {
      done();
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
            diff={diffs.get(diffKey(s))}
            onRefresh={done}
            busy={busy}
            onSelect={() => setSelectedKey(key)}
            onToggleInline={() => toggleInline(s)}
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
        skill’s scripts itself.
      </p>
      {split ? (
        <div className="skills-split">
          {cards}
          {selectedItem && (
            <DetailPane
              key={pendingKey(selectedItem)}
              s={selectedItem}
              diff={diffs.get(diffKey(selectedItem))}
              onRefresh={done}
              busy={busy}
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
function Change({ s, split, selected, open, diff, onRefresh, busy, onSelect, onToggleInline, act }) {
  const key = pendingKey(s);
  const [note, setNote] = useState(null);
  const bs = busyState(busy, s);
  const folder = () => openSkillFolder(s.name, s.scope).catch((e) => setNote(String(e)));
  const id = `diff-${key.replace(/[^a-z0-9]/gi, "-")}`;
  const scopeLabel = s.scope === "global" ? "every project" : `project ${s.scope}`;

  return (
    <li
      className={`change${selected ? " is-selected" : ""}${bs.isItemBusy ? " is-busy" : ""}`}
      aria-busy={bs.isItemBusy || undefined}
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
      {!split && open && <Diff id={id} diff={diff} folder={folder} onRefresh={onRefresh} />}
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
          approveDisabled={!(selected || open) || !Array.isArray(diff?.files)}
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
function DetailPane({ s, diff, onRefresh, busy, act }) {
  const [note, setNote] = useState(null);
  const bs = busyState(busy, s);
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
            approveDisabled={!Array.isArray(diff?.files)}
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
      <Diff id="skills-detail-diff" diff={diff} folder={folder} onRefresh={onRefresh} />
    </aside>
  );
}

/** The line diff of each changed file: removed lines marked −, added lines +, folded runs of unchanged lines …. */
export function Diff({ id, diff, folder, onRefresh }) {
  if (!diff) return <div id={id} className="diff" aria-busy="true"><span className="skel" /></div>;
  if (diff.stale) return (
    <div id={id} className="diff">
      <p className="warn" role="alert">This diff is out of date. Refresh to review the current change.</p>
      <button type="button" className="btn" onClick={() => onRefresh()}>Refresh</button>
    </div>
  );
  if (diff.error) return <p id={id} className="warn" role="alert">{diff.error}</p>;
  return (
    <div id={id} className="diff">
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
