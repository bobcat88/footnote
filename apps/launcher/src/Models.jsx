import "./models.css";
import { useEffect, useId, useRef, useState } from "react";
import {
  Check,
  CircleAlert,
  ExternalLink,
  Loader2,
  MemoryStick,
  Sparkle,
} from "lucide-react";
import { cancelInstall, footnote, mb, num, openLicense, openReceipt, pollVisible } from "./data.js";
import GgufRuntimes from "./GgufRuntimes.jsx";
import ImportGguf from "./ImportGguf.jsx";
import { modelCards } from "./models.js";
import { Failed, PathPill, Scroll, Select, Tip, clip, toast, useRead } from "./ui.jsx";

/** What a licence allows, in plain words, and where its text is. */
const LICENSES = [
  { test: /no commercial|by-nc/i, id: "cc-by-nc-4.0", name: "CC BY-NC 4.0", nc: true,
    text: "Free for personal use and research, with credit to the authors. Not for commercial work: a company product or paid service needs another model." },
  { test: /apache/i, id: "apache-2.0", name: "Apache 2.0",
    text: "Permissive, with a patent grant. Free for any use, commercial included; keep the notice and say what you changed." },
  { test: /\bmit\b/i, id: "mit", name: "MIT",
    text: "Permissive. Free for any use, commercial included; keep the copyright notice." },
];

function License({ license }) {
  const raw = useId().replace(/[^a-zA-Z0-9_-]/g, "");
  const anchor = `--lic-${raw}`;
  const known = LICENSES.find((l) => l.test.test(license));
  return (
    <>
      <button type="button" className={`lic${known?.nc ? " nc" : ""}`} popoverTarget={`lic-${raw}`} style={{ "--anchor": anchor }}
        aria-label={`Licence ${license}: what it allows`}>
        <span>{known?.name ?? license}</span>
      </button>
      <div id={`lic-${raw}`} popover="auto" className="lic-pop lglass" style={{ "--anchor": anchor }}>
        <h3>{known?.name ?? license}</h3>
        <p>{known ? known.text : "See the model's card for its terms before using it at work."}</p>
        {known && (
          <button type="button" className="btn" onClick={() => openLicense(known.id)}>
            Read the licence <ExternalLink size={12} strokeWidth={1.75} />
          </button>
        )}
      </div>
    </>
  );
}

export function Models({ refresh, memories, exec = footnote, cancelDownload = cancelInstall, poll = pollVisible }) {
  const [round, setRound] = useState(0);
  const read = useRead(["models", "list"], round, exec);
  const lastRead = useRef(null); // a reload keeps the screen (and the runtime picker's focus) in place
  if (read.data) lastRead.current = read.data;
  const data = read.data ?? lastRead.current;
  const { error } = read;
  const [busy, setBusy] = useState(null); // { name, progress: {done, total}, error, cancelled }
  const [switching, setSwitching] = useState(null);
  const [switchNote, setSwitchNote] = useState(null);
  const installTokenRef = useRef(0);
  const cancellingRef = useRef(false);

  useEffect(() => {
    if (!busy?.name || !data?.models) return;
    const target = data.models.find((m) => m.name === busy.name);
    if (target?.installed) {
      installTokenRef.current += 1;
      setBusy(null);
    }
  }, [busy?.name, data?.models]);
  // While a download runs, read its progress from the engine's job list (the install itself answers only at the end).
  useEffect(() => {
    if (!busy?.name || busy.error || busy.cancelled) return;
    const token = installTokenRef.current;
    let active = true;
    const stop = poll(
      () =>
        exec("jobs").then((j) => {
          if (!active || installTokenRef.current !== token) return;
          const job = (Array.isArray(j?.jobs) ? j.jobs : []).find((x) => x && typeof x === "object" && typeof x.label === "string" && x.kind === "models.install" && x.state === "running" && x.label.startsWith(busy.name + " "));
          if (job) setBusy((b) => (b && b.name === busy.name && !b.cancelled && !b.error && installTokenRef.current === token ? { ...b, progress: { done: job.done, total: job.total, file: job.label } } : b));
        }, () => {}),
      500,
      { nativeVisible: true },
    );
    return () => {
      active = false;
      stop();
    };
  }, [busy?.name, busy?.error, busy?.cancelled, exec, poll]);
  // A GGUF model needs the optional GGUF runtime (#458): the engine first answers with its offer (version, size, checks) and
  // downloads nothing; `--yes` is sent only after the user accepts it here.
  const install = (name, yes = false) => {
    const token = ++installTokenRef.current;
    cancellingRef.current = false;
    setBusy({ name });
    setSwitchNote(null);
    exec("models", "install", name, ...(yes ? ["--yes"] : [])).then(
      (res) => {
        if (installTokenRef.current !== token) return;
        if (res?.needs_consent && res.runtime) {
          setBusy({ name, offer: res.runtime });
          return;
        }
        setBusy(null);
        setRound((r) => r + 1);
        refresh?.(["status", "plugins"]);
      },
      (e) => {
        if (installTokenRef.current !== token) return;
        setBusy((b) => (b?.cancelled || (cancellingRef.current && String(e).toLowerCase().includes("cancel")) ? b : { name, error: String(e) }));
      },
    );
  };
  const useModels = (names) => {
    setSwitching(names.join("+"));
    setSwitchNote(null);
    footnote("models", "use", ...names).then(
      (res) => {
        setSwitching(null);
        setSwitchNote(res?.note ?? "Active model updated.");
        setRound((r) => r + 1);
        refresh?.(["status"]);
      },
      (e) => {
        setSwitching(null);
        setSwitchNote(`Error: ${e}`);
      },
    );
  };
  const cancel = async () => {
    // Suppress "cancelled" rejections synchronously while awaiting the engine,
    // and report a cancel only once the engine confirms it.
    const token = installTokenRef.current;
    cancellingRef.current = true;
    let rejected = false;
    const ok = await cancelDownload().catch(() => {
      rejected = true;
      return false;
    });
    if (installTokenRef.current !== token) return;
    cancellingRef.current = false;
    if (!ok) {
      if (!rejected) {
        setRound((r) => r + 1);
      }
      return;
    }
    installTokenRef.current += 1;
    setBusy((b) => (b ? { ...b, cancelled: true } : b));
  };
  const imported = () => { setSwitchNote(null); setRound((n) => n + 1); refresh?.(["status"]); };
  if (error) return <div className="body"><Failed error={error} /></div>;
  if (!data) return <div className="body"><span className="skel big" /><span className="skel" /></div>;
  const active = data.models.filter((m) => m.installed && m.used_by_memory);
  const defaultPairInstalled = ["bekko-a8m", "gte-small"].every((n) => data.models.some((m) => m.name === n && m.installed));
  const isDefaultPair = active.length === 2 && active.some((m) => m.name === "bekko-a8m") && active.some((m) => m.name === "gte-small");
  const onDisk = data.models.reduce((n, m) => n + (m.installed ? m.bytes ?? 0 : 0), 0);
  const cards = modelCards(data.models);
  const llama = data.llama !== false;
  const runtime = data.gguf_runtime;
  const ggufReady = llama && runtime?.ready !== false;
  const reembed = typeof memories === "number"
    ? `Use re-embeds your ${num(memories)} ${memories === 1 ? "memory" : "memories"} in the background at the next session start.`
    : "Use re-embeds your memories in the background at the next session start.";
  return (
    <div className="body">
      <section className="hero solo lglass sq">
        <div>
          <div className="kicker">Active for Memory</div>
          <div className="big">
            {active.length ? active.map((m, i) => (
              <span key={m.name}>{i > 0 && <span className="plus">+</span>}{m.name}</span>
            )) : "None"}
          </div>
          <div className="sub">
            {active.length ? active.map((m) => m.role).join(" · ") : "Memory searches by keywords until a model is installed."}
          </div>
        </div>
        <div className="end">
          {active.length > 0 && <KeepInMemory />}
          {defaultPairInstalled && !isDefaultPair && (
            <button type="button" className="btn primary" disabled={!!switching} onClick={() => useModels(["bekko-a8m", "gte-small"])}>
              {switching === "bekko-a8m+gte-small" ? "Switching…" : "Use the default pair"}
            </button>
          )}
        </div>
      </section>
      {switchNote && <p className={switchNote.startsWith("Error:") ? "warn small" : "ok small"} role="status">{switchNote}</p>}
      <div className="models-legend">
        <p className={llama ? "small" : "warn small"}>
          {!llama
            ? "This build loads ONNX models only. GGUF models need a build with llama.cpp; release builds include it."
            : ggufReady
              ? "This build loads both kinds of model: ONNX, and GGUF through the GGUF runtime (llama.cpp)."
              : `ONNX models run as installed. GGUF models also need the optional GGUF runtime (llama.cpp${runtime?.size_bytes ? `, ${mb(runtime.size_bytes)}` : ""}), offered when you install one.`}
        </p>
        <p className="small dimmed">
          Use the MIT default pair, opt into jina-v5-nano for French or mixed corpora, or import your own GGUF model below.{" "}
          <Receipt path="BENCHMARKS.md#embedding-model-comparison" label="Open benchmark measurements in BENCHMARKS.md">Benchmarks</Receipt>
        </p>
      </div>
      <ul className="model-grid" aria-label="Embedding models">
        {cards.map((c) => {
          const m = c.model;
          const blocked = c.gguf && !llama;
          const needsRuntime = c.gguf && llama && !ggufReady;
          const state = m.installed ? (m.used_by_memory ? "active" : "installed") : "install";
          return (
            <li key={c.key} className={`model-card card sq lit${state === "active" ? " on" : ""}`} aria-label={`${c.name}, ${STATE[state]}`}>
              <header className="mc-head">
                <h3 className="mono">{c.name}</h3>
                {state === "active" ? <span className="state-dot">Active</span>
                  : state === "installed" ? <span className="state-dot idle">Installed</span>
                  : <span className="dimmed small">{STATE[state]}</span>}
              </header>
              <p className="mc-role">
                <span className="chip">{c.gguf ? "GGUF" : "ONNX"}</span> {c.role}
              </p>
              {c.tag && <p className={`mc-tag small${c.best ? " ok" : " dimmed"}`}>{c.tag}</p>}
              {m.imported && (
                <p className="small dimmed">
                  {m.family ? `Uses the ${m.family} prefixes.` : "No query or passage prefixes known."}
                </p>
              )}
              {blocked && <p className="warn small">Needs a build with llama.cpp.</p>}
              {needsRuntime && m.installed && <p className="warn small">Needs the GGUF runtime: install it from Plugins.</p>}
              {busy?.name === m.name && busy.offer && (
                <div className="small" role="group" aria-label={`Install the GGUF runtime for ${m.name}`}>
                  <p>
                    {m.name} runs on the optional GGUF runtime (llama.cpp {busy.offer.version}
                    {busy.offer.size_bytes ? `, ${mb(busy.offer.size_bytes)}` : ""}), downloaded from Footnote's release and checked
                    (signature, SHA-256) before it is placed and before each load.
                  </p>
                  <button className="btn primary" type="button" onClick={() => install(m.name, true)}>Install runtime and model</button>{" "}
                  <button className="btn" type="button" onClick={() => { installTokenRef.current += 1; setBusy(null); }}>Not now</button>
                </div>
              )}
              {state === "installed" && !blocked && <p className="small">{reembed}</p>}
              <footer className="mc-foot">
                {c.license ? <License license={c.license} />
                  : <span className="dimmed small">Licence unknown: check the model card before use at work.</span>}
                <span className="mono small dimmed mc-size">
                  {m.installed && m.bytes ? mb(m.bytes) : m.download_bytes ? mb(m.download_bytes) : "–"}
                </span>
                {state === "installed" ? (
                  <button className="btn" type="button" disabled={!!switching || blocked || needsRuntime} onClick={() => useModels([m.name])}
                    aria-label={`Use ${m.name} for Memory`}>
                    {switching === m.name ? "Switching…" : "Use"}
                  </button>
                ) : state === "install" && busy?.name === m.name && !busy.offer ? (
                  <Download busy={busy} total={m.download_bytes} cancel={cancel} retry={() => install(m.name)} />
                ) : state === "install" ? (
                  <button className="btn" type="button" disabled={blocked || (!!busy && !busy.error && !busy.cancelled && !busy.offer)}
                    onClick={() => install(m.name)} aria-label={`Install ${m.name}, ${m.download_bytes ? mb(m.download_bytes) : "size unknown"}`}>
                    Install
                  </button>
                ) : null}
              </footer>
            </li>
          );
        })}
      </ul>
      {llama && <GgufRuntimes round={round} exec={exec} onSwitched={() => { setRound((r) => r + 1); refresh?.(["status", "plugins"]); }} />}
      <div className="bar">
        <PathPill path={data.folder} keep={2} />
        <ImportGguf disabled={!ggufReady} done={imported} />
        {onDisk > 0 && <span className="dimmed small" style={{ marginLeft: "auto" }}>{mb(onDisk)} on disk</span>}
      </div>
    </div>
  );
}

const STATE = { active: "Active", installed: "Installed", install: "Not installed" };

/** A link to a measurement section in `BENCHMARKS.md`, opened on the project's site. */
function Receipt({ path, label, mono, children }) {
  return (
    <button type="button" className={`receipt${mono ? " mono" : ""}`} onClick={() => openReceipt(path)} aria-label={label}>
      {children}{!mono && <span aria-hidden="true"> ↗</span>}
    </button>
  );
}

const KEEP = [[300, "5 min"], [1800, "30 min"], [7200, "2 hours"]];

/** How long the models stay in RAM after the last recall (`memory.resident`, `memory.idle_seconds`): a user's trade of RAM
 * against a reload of about a second. Off means recall by keyword only. A company policy can lock either option. */
function KeepInMemory() {
  const [round, setRound] = useState(0);
  const { data } = useRead(["options"], round);
  const [error, setError] = useState(null);
  const opt = (key) => data?.options.find((o) => o.key === key);
  const resident = opt("memory.resident");
  const idle = opt("memory.idle_seconds");
  if (!resident || !idle) return null;
  const value = resident.value === false ? "off" : idle.value;
  const choices = KEEP.some(([s]) => s === idle.value) ? KEEP : [...KEEP, [idle.value, `${Math.round(idle.value / 60)} min`]];
  const options = [
    { value: "off", label: "Off" },
    ...choices.sort((a, b) => a[0] - b[0]).map(([s, label]) => ({ value: s, label })),
  ];
  const locked = resident.locked || idle.locked;
  if (locked) {
    const shown = options.find((o) => o.value === value)?.label;
    return <span className="dimmed small">Keep in memory: {shown}, set by your company</span>;
  }
  const set = async (v) => {
    setError(null);
    try {
      if (v === "off") await footnote("config", "set", "memory.resident", "false");
      else {
        await footnote("config", "set", "memory.idle_seconds", String(v));
        if (resident.value === false) await footnote("config", "set", "memory.resident", "true");
      }
      setRound((r) => r + 1);
    } catch (e) {
      setError(String(e));
    }
  };
  return (
    <>
      <span className="dimmed small" aria-hidden="true">Keep in memory after use</span>
      <Select value={value} options={options} onChange={set} label="Keep models in memory after use" icon={MemoryStick} />
      {value === "off" && <span className="dimmed small">keyword recall only</span>}
      {error && <span className="warn small" role="alert">{clip(error, 60)}</span>}
    </>
  );
}

/** One model's download: progress of the file being fetched, then the outcome. A cancelled or failed install leaves no model
 * behind (the engine renames each file only once it is complete and its hash checked). */
function Download({ busy, total, cancel, retry }) {
  if (busy.cancelled) return <span className="dimmed small">Cancelled. <button className="btn" type="button" onClick={retry}>Install again</button></span>;
  if (busy.error) return <span className="warn small" role="alert">{clip(busy.error, 60)} <button className="btn" type="button" onClick={retry}>Try again</button></span>;
  const p = busy.progress;
  const pct = p?.total ? Math.min(100, Math.round((100 * p.done) / p.total)) : null;
  return (
    <span className="dl">
      <progress max={100} value={pct ?? undefined} aria-label={`Downloading ${busy.name}`} />
      <span className="mono dimmed small">{p ? `${mb(p.done)}${p.total ? ` / ${mb(p.total)}` : ""}` : total ? `0 / ${mb(total)}` : "starting"}</span>
      <button className="btn" type="button" onClick={cancel}>Cancel</button>
    </span>
  );
}
export default Models;
