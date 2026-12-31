import { useEffect, useRef, useState } from "react";
import { footnote, openLicense } from "./data.js";
import { ggufRuntimes, hardwareLabel, matchedBenchmarks, runtimeName, safeProviderId, trustLabel } from "./gguf.js";
import { useRead } from "./ui.jsx";

/** The GGUF runtime picker (#1257): the open-source default and any added ABI v3 provider, side by side. Switching is
 * confirmed here; the engine checks signatures and ABI and keeps the current runtime if they fail. Renders nothing when
 * the engine does not report providers. */
export default function GgufRuntimes({ round = 0, exec = footnote, onSwitched }) {
  const read = useRead(["plugins", "list"], round, exec);
  const last = useRef(null);
  if (read.data) last.current = read.data;
  const [asking, setAsking] = useState(null); // provider id awaiting confirmation
  const [switching, setSwitching] = useState(null);
  const [note, setNote] = useState(null); // { ok, text }
  const heading = useRef(null);
  const triggers = useRef(new Map());
  const returnTo = useRef(null);

  // Focus goes back once the button that asked is enabled again.
  useEffect(() => {
    if (asking || switching || !returnTo.current) return;
    const el = triggers.current.get(returnTo.current);
    returnTo.current = null;
    el?.focus();
  }, [asking, switching]);

  const state = ggufRuntimes(last.current);
  if (!state) return read.error && read.error !== "ENGINE_MISSING" ? <p className="warn small" role="alert">GGUF runtimes could not be read: {read.error}</p> : null;
  const benches = matchedBenchmarks(state.providers);

  const cancel = (id) => {
    returnTo.current = id;
    setAsking(null);
  };
  const confirm = (p) => {
    setSwitching(p.id);
    setNote(null);
    const call = p.default ? exec("plugins", "reset") : exec("plugins", "select", p.id);
    call.then(
      (res) => {
        setSwitching(null);
        setAsking(null);
        setNote({
          ok: true,
          text: res?.default_installed === false
            ? `Reset to the default. No copy of it was kept: install it again from Plugins${res.command ? ` (${res.command})` : ""}.`
            : `${runtimeName(p)} is now the GGUF runtime.`,
        });
        heading.current?.focus();
        onSwitched?.();
      },
      (e) => {
        setSwitching(null);
        returnTo.current = p.id;
        setAsking(null);
        setNote({ ok: false, text: `${runtimeName(p)} was not activated: ${e}` });
      },
    );
  };

  return (
    <section className="runtimes" aria-labelledby="runtimes-title">
      <h2 id="runtimes-title" ref={heading} tabIndex={-1}>GGUF runtime</h2>
      <p className="small dimmed">
        The library that runs GGUF models. Benchmarks come from each package's signed manifest; runs on different hardware are
        not compared.
      </p>
      <div role="status" aria-live="polite">{note?.ok && <p className="ok small">{note.text}</p>}</div>
      {note && !note.ok && <p className="warn small runtime-wrap" role="alert">{note.text}</p>}
      <ul className="model-grid" aria-label="GGUF runtimes">
        {state.providers.map((p, i) => {
          const name = runtimeName(p);
          const { bench, other } = benches[i];
          const canSwitch = !p.active && !p.error && (p.default ? state.active != null : safeProviderId(p.id));
          return (
            <li key={p.id} className={`model-card card sq lit${p.active ? " on" : ""}`} aria-label={`${name}${p.active ? ", active" : ""}`}>
              <header className="mc-head">
                <h3>{name}</h3>
                {p.active ? <span className="state-dot">Active</span>
                  : <span className="dimmed small">{p.installed ? "Installed" : "Not installed"}</span>}
              </header>
              <p className="mc-role">
                {p.default && <span className="chip">Default</span>} <span className="small">{trustLabel(p)}</span>
              </p>
              {p.publisher_key && <p className="small dimmed runtime-wrap">Publisher key <span className="mono">{p.publisher_key}</span></p>}
              {p.default ? (
                <button type="button" className="btn runtime-licence" onClick={() => openLicense("mit")}>Read the MIT licence</button>
              ) : !p.error && (
                <p className="small dimmed runtime-wrap">
                  {p.license_notice ? <>Licence notice: <span className="mono">{p.license_notice}</span></> : "No licence notice in the package."}
                </p>
              )}
              {p.error ? <p className="warn small runtime-wrap">Cannot be used: {p.error}</p> : bench ? (
                <div className="runtime-bench" role="group" aria-label={`Benchmark for ${name}`}>
                  <p className="small dimmed">Measured on {hardwareLabel(bench)}</p>
                  <dl>
                    {bench.metrics.map((m) => <div key={m.label}><dt>{m.label}</dt><dd className="mono">{m.value}</dd></div>)}
                  </dl>
                </div>
              ) : (
                <div className="runtime-bench" role="group" aria-label={`Benchmark for ${name}`}>
                  <p className="small dimmed">No matched benchmark recorded.</p>
                  {other && <p className="small dimmed">Its run was measured on other hardware ({other}).</p>}
                </div>
              )}
              {asking === p.id ? (
                <div className="confirm" role="group" aria-label={`Confirm switching to ${name}`}
                  onKeyDown={(e) => e.key === "Escape" && !switching && cancel(p.id)}>
                  <p><strong>{p.default ? "Reset to the open-source default?" : `Switch to ${name}?`}</strong></p>
                  <p>
                    {trustLabel(p)}. {p.default ? "Its kept copy is restored; without one, install it again from Plugins."
                      : "It is native code that runs with your rights. Signatures and ABI are checked first; if they fail, nothing changes."}
                  </p>
                  <div className="actions">
                    <button type="button" className="btn primary" disabled={!!switching} onClick={() => confirm(p)}>
                      {switching ? "Switching…" : p.default ? "Reset to default" : "Switch runtime"}
                    </button>
                    <button type="button" className="btn" disabled={!!switching} onClick={() => cancel(p.id)} autoFocus>Keep current</button>
                  </div>
                </div>
              ) : canSwitch && (
                <footer className="mc-foot">
                  <button type="button" className="btn" disabled={!!switching}
                    ref={(el) => { if (el) triggers.current.set(p.id, el); else triggers.current.delete(p.id); }}
                    onClick={() => { setNote(null); setAsking(p.id); }}
                    aria-label={p.default ? "Reset to the default GGUF runtime" : `Use ${name} as the GGUF runtime`}>
                    {p.default ? "Reset to default" : "Use this runtime"}
                  </button>
                </footer>
              )}
            </li>
          );
        })}
      </ul>
    </section>
  );
}
