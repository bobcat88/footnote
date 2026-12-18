import { useCallback, useEffect, useId, useRef, useState } from "react";
import { CircleAlert, HeartPulse, Lock, RefreshCw } from "lucide-react";
import { footnote } from "./data.js";
import { Tip, clip, toast } from "./ui.jsx";
import { FIELDS, LAST_ARGS, RUN_ARGS, describeLast, lifetimeLabel, optionValue, parseTtl, rangeHint, rangeOf, runSummary } from "./memoryHealth.js";

// Memory health (#312): handoffs and session notes past their lifetime leave recall. The engine checks when its background
// service starts and once a day; this card shows the last check, runs one now, and edits the two lifetimes
// (`memory.handoff_ttl_hours`, `memory.session_ttl_days`). Everything it shows comes from `footnote options` and
// `footnote memory health --last`: the lifetimes and their range are the engine's, never copied here.

/** One lifetime: a number field that saves when you leave it or press Enter, and says why when the value is not accepted. */
function Lifetime({ field, option, onSaved }) {
  const id = useId();
  const saved = optionValue(field, option);
  const range = rangeOf(field, option);
  const [draft, setDraft] = useState(String(saved));
  const [error, setError] = useState(null);
  const [busy, setBusy] = useState(false);
  const busyRef = useRef(false);
  useEffect(() => setDraft(String(saved)), [saved]);

  const commit = async () => {
    if (busyRef.current) return;
    if (draft.trim() === String(saved)) return setError(null);
    const parsed = parseTtl(draft, range, field.unit);
    if (!parsed.ok) return setError(parsed.error);
    setError(null);
    busyRef.current = true;
    setBusy(true);
    try {
      await footnote("config", "set", field.key, String(parsed.value));
      onSaved();
    } catch (e) {
      setError(clip(String(e), 120));
      setDraft(String(saved));
    } finally {
      busyRef.current = false;
      setBusy(false);
    }
  };

  if (option?.locked) {
    return (
      <div className="mh-field">
        <span className="mh-label">{field.label}</span>
        <span className="locked">
          <Lock size={12} strokeWidth={2} aria-hidden="true" />
          {lifetimeLabel(saved, field.unit)}, set by your company
        </span>
        {option.reason && <span className="small dimmed">{option.reason}</span>}
      </div>
    );
  }
  return (
    <div className="mh-field">
      <label className="mh-label" htmlFor={id}>{field.label}</label>
      <span className="mh-input">
        <input id={id} className="input mono" type="text" inputMode="numeric" autoComplete="off" value={draft} disabled={busy}
          aria-invalid={error ? "true" : undefined} aria-describedby={`${id}-hint`}
          onChange={(e) => setDraft(e.target.value)} onBlur={commit}
          onKeyDown={(e) => {
            if (e.key === "Enter") commit();
            if (e.key === "Escape") { setDraft(String(saved)); setError(null); }
          }} />
        <span className="mh-unit">{field.unit}</span>
      </span>
      <span id={`${id}-hint`} className={`small ${error ? "warn" : "dimmed"}`} role={error ? "alert" : undefined}>
        {error ?? rangeHint(saved, field.unit, range)}
      </span>
    </div>
  );
}

export default function MemoryHealth({ onRan }) {
  const [round, setRound] = useState(0);
  const [state, setState] = useState({ loading: true });
  const [running, setRunning] = useState(false);
  const [runError, setRunError] = useState(null);
  const sawRound = useRef(-1);

  useEffect(() => {
    let live = true;
    // Show the last result while a re-read is in flight; only the first read has no result to keep.
    if (sawRound.current < 0) setState({ loading: true });
    sawRound.current = round;
    Promise.all([footnote(...LAST_ARGS), footnote("options")]).then(
      ([health, options]) => live && setState({ health, options }),
      (error) => live && setState({ error: String(error) }),
    );
    return () => { live = false; };
  }, [round]);

  const reread = useCallback(() => setRound((r) => r + 1), []);

  const run = async () => {
    setRunning(true);
    setRunError(null);
    try {
      const report = await footnote(...RUN_ARGS);
      toast(runSummary(report));
      reread();
      onRan?.(report);
    } catch (e) {
      setRunError(String(e));
    } finally {
      setRunning(false);
    }
  };

  if (state.loading) {
    return (
      <section className="card setting skel-card mh" aria-busy="true" aria-label="Memory health, loading">
        <span className="skel w30" />
        <span className="skel w70" />
        <span className="skel w40" />
      </section>
    );
  }
  if (state.error) {
    return (
      <section className="card setting mh" aria-labelledby="mh-title">
        <div className="title"><h2 id="mh-title">Memory health</h2></div>
        <p className="copy warn" role="alert">
          {state.error === "ENGINE_MISSING" ? "The Footnote engine was not found." : clip(state.error, 160)}
        </p>
        <div className="actions">
          <button type="button" className="btn" onClick={reread}>Try again</button>
        </div>
      </section>
    );
  }

  const line = describeLast(state.health?.last);
  const option = (key) => state.options?.options?.find((o) => o.key === key);
  const failed = line.state === "error" || runError;
  return (
    <section className="card setting mh" aria-labelledby="mh-title">
      <div className="title">
        <h2 id="mh-title"><HeartPulse size={15} strokeWidth={1.9} aria-hidden="true" /> Memory health</h2>
        <Tip className="mh-run" tip="Retire handoffs and session notes that are past their lifetime, now. They stay as history.">
          <button type="button" className="btn primary icon-btn" onClick={run} disabled={running} aria-busy={running}>
            <RefreshCw size={12} strokeWidth={2} className={running ? "spin" : ""} aria-hidden="true" />
            {running ? "Checking…" : "Run now"}
          </button>
        </Tip>
      </div>
      <div className="mh-last" role="status" aria-live="polite">
        <p className={`copy mh-line${failed ? " is-error" : ""}`}>
          {failed && <CircleAlert size={14} strokeWidth={2} aria-hidden="true" />}
          <span>{runError ? "The check could not run" : line.text}</span>
        </p>
        <p className={`small ${failed ? "warn" : "dimmed"}`}>{runError ? clip(runError, 200) : clip(line.detail, 200)}</p>
      </div>
      <div className="mh-fields">
        {FIELDS.map((f) => <Lifetime key={f.key} field={f} option={option(f.key)} onSaved={reread} />)}
      </div>
    </section>
  );
}
