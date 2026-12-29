import "./memory.css";
import { memo, useCallback, useEffect, useMemo, useState } from "react";
import { ChevronLeft, ChevronRight, ChevronRight as Chev, FolderTree, Heart, Layers, Lightbulb, MessagesSquare, Search, Wrench } from "lucide-react";
import { footnote, num } from "./data.js";
import { Select, Tip, Trash, Verdict, clip } from "./ui.jsx";
import { nameOf } from "./format.js";
import MemoryHealth from "./MemoryHealth.jsx";

const KINDS = ["", "preference", "fact", "fix", "session"];
const PAGE = 50;
const KIND_ICON = { preference: Heart, fact: Lightbulb, fix: Wrench, session: MessagesSquare };

/** A memory's kind as a pictogram in its own colour; the word is in the tooltip and for screen readers. */
export function KindIcon({ kind, small }) {
  const Icon = KIND_ICON[kind] ?? Layers;
  const label = kind || "memory";
  return (
    <Tip tip={kind}>
      <span className={`kind-ic ${kind}`} role="img" aria-label={label} style={small ? { width: 20, height: 20 } : undefined}>
        <Icon size={small ? 11 : 13} strokeWidth={2} aria-hidden="true" />
      </span>
    </Tip>
  );
}

export default function Memory({ refresh }) {
  const [project, setProject] = useState("");
  const [kind, setKind] = useState("");
  const [filter, setFilter] = useState("");
  const [offset, setOffset] = useState(0);
  const [round, setRound] = useState(0);
  const [state, setState] = useState({ loading: true });
  const [busyIds, setBusyIds] = useState(() => new Set());
  const [actionError, setActionError] = useState(null);
  const [open, setOpen] = useState(() => new Set());

  const loadList = useCallback(() => {
    const args = ["memory-list"];
    if (project) args.push("--project", project);
    if (kind) args.push("--kind", kind);
    args.push("--limit", String(PAGE), "--offset", String(offset));
    let live = true;
    setState((s) => ({ ...s, loading: true, error: null }));
    footnote(...args).then(
      (data) => live && setState({ loading: false, data }),
      (error) => live && setState({ loading: false, error: String(error) }),
    );
    return () => { live = false; };
  }, [project, kind, offset]);

  useEffect(() => loadList(), [loadList, round]);

  // Global preferences agents saved wait here until the user approves (memory-restore) or rejects (forget) them (#207).
  const [pending, setPending] = useState([]);
  const [pendingError, setPendingError] = useState(null);
  useEffect(() => {
    let live = true;
    setPendingError(null);
    footnote("memory-review").then(
      (r) => {
        if (!live) return;
        setPending(r.pending ?? []);
        setPendingError(null);
      },
      (e) => {
        if (!live) return;
        setPending([]);
        setPendingError(String(e));
      },
    );
    return () => { live = false; };
  }, [round]);

  const forget = useCallback(async (id, cmd = "forget") => {
    setBusyIds((s) => new Set(s).add(id));
    setActionError(null);
    try {
      await footnote(cmd, String(id));
      setRound((r) => r + 1);
      refresh?.(["status", "activity"]);
    } catch (e) {
      setActionError({ id, cmd, message: String(e) });
    } finally {
      setBusyIds((s) => {
        const next = new Set(s);
        next.delete(id);
        return next;
      });
    }
  }, [refresh]);
  // Stable, so `memo(Row)` holds: a row hands its own id back.
  const remove = useCallback((id) => forget(id), [forget]);
  const approve = useCallback((id) => forget(id, "memory-restore"), [forget]);
  const flip = useCallback((id) => setOpen((o) => {
    const n = new Set(o);
    if (n.has(id)) n.delete(id); else n.add(id);
    return n;
  }), []);

  const data = state.data;
  const q = filter.trim().toLowerCase();
  const memories = useMemo(() => (data?.memories ?? []).filter(
    (m) => !q || (m.text ?? "").toLowerCase().includes(q) || (m.scope ?? "").toLowerCase().includes(q) || (Array.isArray(m.tags) ? m.tags : []).some((t) => typeof t === "string" && t.toLowerCase().includes(q)),
  ), [data?.memories, q]);
  const total = data?.total ?? 0;
  useEffect(() => {
    if (!data) return;
    const maxOffset = total > 0 ? Math.floor((total - 1) / PAGE) * PAGE : 0;
    if (offset > maxOffset) setOffset(maxOffset);
  }, [data, total, offset]);
  const scopes = useMemo(
    () => [{ value: "", label: "All scopes", hint: num(total) }, ...(data?.scopes ?? []).map((s) => ({ value: s.scope, label: s.scope, hint: num(s.memories) }))],
    [data?.scopes, total],
  );
  const kinds = useMemo(() => KINDS.map((k) => ({ value: k, label: k || "All kinds" })), []);

  return (
    <div className="body">
      <div className="toolbar">
        <label className="search-box">
          <Search size={14} strokeWidth={1.9} aria-hidden="true" />
          <input className="input" placeholder="Filter this page" value={filter} onChange={(e) => setFilter(e.target.value)}
            aria-label="Filter the memories on this page" />
        </label>
        <Select value={project} options={scopes} onChange={(v) => { setProject(v); setOffset(0); }} label="Scope" icon={FolderTree} />
        <Select value={kind} options={kinds} onChange={(v) => { setKind(v); setOffset(0); }} label="Kind" icon={Layers} />
        <span className="count">{data ? `${num(memories.length)} of ${num(total)}` : ""}</span>
        {(total > PAGE || offset > 0) && (
          <span className="pager">
            <Tip tip="Previous page">
              <button type="button" className="ic-btn" disabled={offset === 0} onClick={() => setOffset(Math.max(0, offset - PAGE))} aria-label="Previous page">
                <ChevronLeft size={15} strokeWidth={1.9} />
              </button>
            </Tip>
            <span className="dimmed small mono">{offset + 1}–{Math.min(offset + PAGE, total)}</span>
            <Tip tip="Next page">
              <button type="button" className="ic-btn" disabled={offset + PAGE >= total} onClick={() => setOffset(offset + PAGE)} aria-label="Next page">
                <ChevronRight size={15} strokeWidth={1.9} />
              </button>
            </Tip>
          </span>
        )}
      </div>

      <MemoryHealth onRan={() => { setRound((r) => r + 1); refresh?.(["status", "activity"]); }} />

      {actionError && (
        <div className="empty warn" role="alert">
          <span>{actionError.message}</span>{" "}
          <button type="button" className="btn" disabled={busyIds.has(actionError.id)}
            onClick={() => forget(actionError.id, actionError.cmd)}>Retry</button>{" "}
          <button type="button" className="btn" onClick={() => setActionError(null)}>Dismiss</button>
        </div>
      )}

      {pendingError && (
        <div className="empty warn" role="alert">
          <span>Could not load pending approvals: {pendingError}</span>{" "}
          <button type="button" className="btn" onClick={() => setRound((r) => r + 1)}>Retry</button>
        </div>
      )}

      {pending.length > 0 && (
        <section className="group sub" aria-labelledby="review-title" style={{ marginTop: 0 }}>
          <h2 id="review-title" className="heading">
            Waiting for your review<span className="count">{pending.length}</span>
          </h2>
          <p className="dimmed small">Global preferences an agent saved. None is used until you approve it.</p>
          <ul className="memos">
            {pending.map((m) => (
              <Row key={m.id} m={m} open={open.has(m.id)} flip={flip} review busy={busyIds.has(m.id)}
                onApprove={approve} onRemove={remove} />
            ))}
          </ul>
        </section>
      )}

      {state.error ? (
        <p className="empty warn" role="alert">{state.error}</p>
      ) : state.loading && !data ? (
        <span className="skel" />
      ) : memories.length === 0 ? (
        <p className="empty">No memories match this filter.</p>
      ) : (
        <ul className="memos" aria-label="Memories">
          {memories.map((m) => (
            <Row key={m.id} m={m} open={open.has(m.id)} flip={flip} busy={busyIds.has(m.id)} onRemove={remove} />
          ))}
        </ul>
      )}
    </div>
  );
}

/**
 * One memory: chevron, id, kind, its name, scope, date and the actions; a click opens the full text below.
 * The right-hand slot holds the trash, or for a `review` row (styled as pending) approve and reject, where rejecting is
 * `onRemove`. `flip`, `onApprove` and `onRemove` get the memory's id: pass stable callbacks so `memo` holds.
 * `date` and `scope` default to the memory's own fields; the inbox passes its fallbacks. `idPrefix` keeps
 * the body id unique when the same memory can show in two lists.
 */
export const Row = memo(function Row({ m, open, flip, review, busy, onApprove, onRemove, date = m.observed_at, scope = m.scope, idPrefix = "memo" }) {
  const body = `${idPrefix}-${m.id}`;
  const scopeText = scope ?? "";
  return (
    <li className={`memo surface sq lit${review ? " review" : ""}`} data-open={open}>
      <div className="memo-head">
        <Chev size={14} strokeWidth={2} className="memo-chev" aria-hidden="true" />
        <span className="memo-id">#{m.id}</span>
        <KindIcon kind={m.kind} />
        <button type="button" className="memo-name" aria-expanded={open} aria-controls={body}
          onClick={() => flip(m.id)}>
          {nameOf(m.text)}
        </button>
        <Tip tip={scopeText.length > 22 ? scopeText : null}><span className="chip memo-scope">{clip(scopeText, 22)}</span></Tip>
        <span className="memo-date">{date}</span>
        <span className="memo-actions">
          {review
            ? <Verdict what={`memory #${m.id}`} busy={busy} approveTip="Approve: agents may use it" rejectTip="Reject: forget it"
                onApprove={() => onApprove(m.id)} onReject={() => onRemove(m.id)} />
            : <Trash what={`memory #${m.id}`} busy={busy} onConfirm={() => onRemove(m.id)} />}
        </span>
      </div>
      <div className="memo-body" id={body} role="region" aria-label={`Memory #${m.id}`} inert={!open}>
        {open && <div>
          <p className="memo-text">{m.text}</p>
          <div className="memo-meta">
            <span>{m.kind}</span>
            <span>{scopeText}</span>
            {m.origin && <span>from {m.origin}</span>}
            {(Array.isArray(m.tags) ? m.tags : [])
              .filter((t) => typeof t === "string")
              .map((t, i) => (
                <span key={`${t}-${i}`} className="mono">#{t}</span>
              ))}
          </div>
        </div>}
      </div>
    </li>
  );
});
