import "./usage.css";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { ExternalLink, Info, Lock, RefreshCw } from "lucide-react";
import { AGENTS, footnote, mb, num, openSupport, shortDate } from "./data.js";
import {
  LEAN_EXCLUSION_NOTE,
  LEAN_TIERS,
  leanCommandsForPictoClick,
  leanCommandsForToggle,
  leanView,
  nextLeanTier,
} from "./lean.js";
import { Switch, Tabs, Tip, toast } from "./ui.jsx";
import { formatUsd, sumTokens, tokens } from "./format.js";


const AGENT_COLORS = {
  "claude-code": "var(--c1)",
  antigravity: "var(--c2)",
  codex: "var(--c3)",
  "deepseek-harness": "var(--c4)",
};
const resetsIn = (m) => (m >= 1440 ? `${Math.round(m / 1440)} d` : m >= 60 ? `${Math.floor(m / 60)} h ${m % 60} min` : `${m} min`);
const agentInfo = (id) => ({ label: AGENTS[id] ?? id, color: AGENT_COLORS[id] ?? "var(--mute)" });

function smoothPath(pts) {
  if (pts.length === 0) return "";
  if (pts.length === 1) return `M${pts[0][0]},${pts[0][1]}`;
  let d = `M${pts[0][0].toFixed(1)},${pts[0][1].toFixed(1)}`;
  for (let i = 0; i < pts.length - 1; i++) {
    const p0 = pts[Math.max(0, i - 1)];
    const p1 = pts[i];
    const p2 = pts[i + 1];
    const p3 = pts[Math.min(pts.length - 1, i + 2)];
    // Clamp control points between the two ends so the curve never overshoots (no dips below zero).
    const lo = Math.min(p1[1], p2[1]), hi = Math.max(p1[1], p2[1]);
    const clamp = (v) => Math.min(hi, Math.max(lo, v));
    const cp1x = p1[0] + (p2[0] - p0[0]) / 6;
    const cp1y = clamp(p1[1] + (p2[1] - p0[1]) / 6);
    const cp2x = p2[0] - (p3[0] - p1[0]) / 6;
    const cp2y = clamp(p2[1] - (p3[1] - p1[1]) / 6);
    d += ` C${cp1x.toFixed(1)},${cp1y.toFixed(1)} ${cp2x.toFixed(1)},${cp2y.toFixed(1)} ${p2[0].toFixed(1)},${p2[1].toFixed(1)}`;
  }
  return d;
}

export function DailyChart({ byDay, byDayAgent, agents, metric }) {
  const [hover, setHover] = useState(null);
  const frame = useRef(0);
  useEffect(() => () => cancelAnimationFrame(frame.current), []);
  const W = 640, H = 196, padL = 48, padR = 14, padT = 14, padB = 26;
  const cw = W - padL - padR;
  const ch = H - padT - padB;

  const { dates, series, maxV, xs, paths, labelIdx } = useMemo(() => {
    const dates = byDay.map((d) => d.date);
    if (dates.length === 0) {
      return { dates, series: [], maxV: 1e-6, xs: [], paths: [], labelIdx: [] };
    }
    const val = (row) => (metric === "cost" ? row.api_price_usd ?? 0 : sumTokens(row));

    // Build one series per agent (falling back to overall total if by_day_agent isn't present).
    let series;
    if (byDayAgent?.length > 0 && agents.length > 0) {
      const byKey = new Map();
      for (const r of byDayAgent) {
        const key = `${r.date}|${r.agent}`;
        if (!byKey.has(key)) byKey.set(key, r);
      }
      series = agents.map((a) => ({
        id: a.agent,
        color: agentInfo(a.agent).color,
        values: dates.map((dt) => {
          const hit = byKey.get(`${dt}|${a.agent}`);
          return hit ? val(hit) : 0;
        }),
      }));
    } else {
      series = [{ id: "all", color: "var(--c1)", values: byDay.map(val) }];
    }

    let maxV = 1e-6;
    for (const s of series) {
      for (const v of s.values) {
        if (v > maxV) maxV = v;
      }
    }
    const y = (v) => padT + ch - (v / maxV) * ch;
    const xs = dates.map((_, i) => (dates.length === 1 ? padL + cw / 2 : padL + (i / (dates.length - 1)) * cw));
    const paths = series.map((s) => {
      const pts = s.values.map((v, i) => [xs[i], y(v)]);
      const line = smoothPath(pts);
      const area = `${line} L${pts[pts.length - 1][0].toFixed(1)},${(padT + ch).toFixed(1)} L${pts[0][0].toFixed(1)},${(padT + ch).toFixed(1)} Z`;
      return { id: s.id, color: s.color, pts, line, area };
    });
    const labelIdx = dates.length <= 4 ? dates.map((_, i) => i) : [0, Math.floor((dates.length - 1) / 2), dates.length - 1];
    return { dates, series, maxV, xs, paths, labelIdx };
  }, [byDay, byDayAgent, agents, metric, cw, ch]);

  const ticks = [0, 0.5, 1];
  const fmtTick = useCallback((v) => (metric === "cost" ? formatUsd(v) : tokens(Math.round(v))), [metric]);
  const hi = hover != null && hover < dates.length ? hover : null;
  const pick = (e) => {
    const target = e.currentTarget, clientX = e.clientX;
    cancelAnimationFrame(frame.current);
    frame.current = requestAnimationFrame(() => {
      const r = target.getBoundingClientRect();
      const vx = ((clientX - r.left) / r.width) * W;
      setHover(dates.length === 1 ? 0 : Math.max(0, Math.min(dates.length - 1, Math.round(((vx - padL) / cw) * (dates.length - 1)))));
    });
  };
  const onKey = (e) => {
    if (e.key === "ArrowLeft" || e.key === "ArrowRight") {
      e.preventDefault();
      const step = e.key === "ArrowLeft" ? -1 : 1;
      setHover((h) => Math.max(0, Math.min(dates.length - 1, (h ?? (step > 0 ? -1 : dates.length)) + step)));
    } else if (e.key === "Escape") setHover(null);
  };
  const title = metric === "cost" ? "Daily API list cost" : "Daily processed tokens";
  const staticGeometry = useMemo(() => (
    <>
      <defs>
        {series.map((s) => (
          <linearGradient key={s.id} id={`ug-${s.id}`} x1="0" y1="0" x2="0" y2="1">
            <stop offset="0%" style={{ stopColor: s.color, stopOpacity: 0.22 }} />
            <stop offset="100%" style={{ stopColor: s.color, stopOpacity: 0.01 }} />
          </linearGradient>
        ))}
      </defs>
      {ticks.map((f) => {
        const yy = padT + ch * (1 - f);
        return (
          <g key={f}>
            <line x1={padL} y1={yy} x2={W - padR} y2={yy} className="chart-grid" />
            <text x={padL - 8} y={yy + 3} textAnchor="end" className="chart-axis">{fmtTick(maxV * f)}</text>
          </g>
        );
      })}
      {paths.map((p) => (
        <g key={p.id}>
          {p.pts.length > 1 && <path d={p.area} fill={`url(#ug-${p.id})`} />}
          <path d={p.line} fill="none" style={{ stroke: p.color }} strokeWidth="1.8" />
          {p.pts.length <= 14 && p.pts.map(([px, py], i) => (
            <circle key={dates[i]} cx={px} cy={py} r={2.5} style={{ fill: p.color }} opacity={0.85} />
          ))}
        </g>
      ))}
      {labelIdx.map((i) => (
        <text key={dates[i]} x={xs[i]} y={H - 6} textAnchor={i === 0 ? "start" : i === dates.length - 1 ? "end" : "middle"} className="chart-axis">
          {shortDate(dates[i]).toUpperCase()}
        </text>
      ))}
    </>
  ), [series, paths, dates, maxV, xs, labelIdx, ch, fmtTick]);

  if (dates.length === 0) return <p className="dimmed small">No daily activity in this period.</p>;

  return (
    <div className="usage-chart">
      <div className="usage-chart-title">{title}</div>
      <div className="usage-chart-plot">
      <svg viewBox={`0 0 ${W} ${H}`} width="100%" role="img" aria-label={`${title}. Hover or use arrow keys to read each day.`} tabIndex={0}
        onMouseMove={pick} onMouseLeave={() => { cancelAnimationFrame(frame.current); setHover(null); }} onKeyDown={onKey} onBlur={() => { cancelAnimationFrame(frame.current); setHover(null); }}>
        {staticGeometry}
        {hi != null && (
          <g className="chart-hover-layer">
            <line x1={xs[hi]} x2={xs[hi]} y1={padT} y2={padT + ch} className="chart-cursor" />
            {paths.map((p) => {
              const pt = p.pts[hi];
              return pt ? <circle key={p.id} cx={pt[0]} cy={pt[1]} r={4} style={{ fill: p.color }} opacity={1} /> : null;
            })}
          </g>
        )}
      </svg>
      {hi != null && (
        <div className={`chart-tip${xs[hi] > W * 0.6 ? " left" : ""}`} style={{ left: `${(100 * xs[hi]) / W}%` }} aria-live="polite">
          <b>{shortDate(dates[hi])}</b>
          {series
            .map((s) => ({ s, v: s.values[hi] }))
            .sort((a, b) => b.v - a.v)
            .map(({ s, v }) => (
              <span key={s.id}>
                <i style={{ background: s.color }} />
                <span className="dimmed">{s.id === "all" ? "All agents" : agentInfo(s.id).label}</span>
                <b className="mono">{fmtTick(v)}</b>
              </span>
            ))}
          {series.length > 1 && (
            <span className="chart-tip-total">
              <span className="dimmed">Total</span>
              <b className="mono">{fmtTick(series.reduce((a, s) => a + s.values[hi], 0))}</b>
            </span>
          )}
        </div>
      )}
      </div>
    </div>
  );
}

const LEAN_BARS = [
  { x: 1, y: 12, height: 5 },
  { x: 6.5, y: 9, height: 8 },
  { x: 12, y: 5, height: 12 },
  { x: 17.5, y: 1, height: 16 },
];

function LeanEffortSvg({ activeBars, pulse = 0 }) {
  return (
    <svg viewBox="0 0 22 18" width="22" height="18" aria-hidden="true" className="lean-effort-svg">
      <g key={pulse} className={pulse > 0 ? "is-pop" : undefined}>
        {LEAN_BARS.map((bar, i) => (
          <rect
            key={bar.x}
            x={bar.x}
            y={bar.y}
            width="3.5"
            height={bar.height}
            rx="1.5"
            style={{ "--i": i }}
            className={i < activeBars ? "lean-bar on" : "lean-bar off"}
          />
        ))}
      </g>
    </svg>
  );
}

function LeanEffortPicto({ view, busy, pulse, onCycle }) {
  const tip = view.enabled
    ? `${view.tier.label} (${view.activeBars}/4) — ${view.tier.summary} Click to cycle.`
    : "Off (0/4) — Click to enable Lean B at Lite (default).";
  const label = view.enabled
    ? `Lean B effort: ${view.tier.label} (${view.activeBars} of 4). Click to cycle effort level.`
    : "Lean B effort: Off (0 of 4). Click to enable Lean B at Lite.";
  const onKey = (e) => {
    if (e.key === "ArrowRight" || e.key === "ArrowUp") {
      e.preventDefault();
      onCycle(1);
    } else if (e.key === "ArrowLeft" || e.key === "ArrowDown") {
      e.preventDefault();
      onCycle(-1);
    }
  };
  return (
    <Tip tip={tip}>
      <button
        type="button"
        className={`lean-picto${view.enabled ? " on" : " off"}`}
        disabled={busy}
        aria-label={label}
        onClick={() => onCycle(1)}
        onKeyDown={onKey}
      >
        <LeanEffortSvg activeBars={view.activeBars} pulse={pulse} />
      </button>
    </Tip>
  );
}

function LeanBCard() {
  const [round, setRound] = useState(0);
  const [optState, setOptState] = useState({ loading: true });
  const [busy, setBusy] = useState(false);
  const [pulse, setPulse] = useState(0);
  const [saveError, setSaveError] = useState(null);
  const [savedMsg, setSavedMsg] = useState(null);

  useEffect(() => {
    let live = true;
    setOptState((s) => ({ ...s, loading: true, error: null }));
    footnote("options").then(
      (data) => live && setOptState({ loading: false, data }),
      (error) => live && setOptState({ loading: false, error: String(error) }),
    );
    return () => { live = false; };
  }, [round]);

  if (optState.error) {
    return (
      <section className="usage-lean" aria-labelledby="lean-b-title">
        <div className="lean-title-row">
          <h2 id="lean-b-title" className="section">Footnote Lean B</h2>
          <span className="lean-badge">Experimental</span>
        </div>
        <div className="lean-card sq">
          <p className="small warn" role="alert">
            {optState.error === "ENGINE_MISSING" ? "The Footnote engine was not found." : optState.error}
          </p>
          <div className="actions">
            <button type="button" className="btn" onClick={() => setRound((r) => r + 1)}>Retry</button>
          </div>
        </div>
      </section>
    );
  }

  if (optState.loading && !optState.data) {
    return (
      <section className="usage-lean" aria-labelledby="lean-b-title">
        <div className="lean-title-row">
          <h2 id="lean-b-title" className="section">Footnote Lean B</h2>
          <span className="lean-badge">Experimental</span>
        </div>
        <div className="lean-card sq" aria-busy="true">
          <span className="sr-only" role="status">Reading Lean B settings…</span>
          <span className="skel line w30" />
          <span className="skel prose w70" />
        </div>
      </section>
    );
  }

  const view = leanView(optState.data);
  if (!view.supported) {
    return (
      <section className="usage-lean" aria-labelledby="lean-b-title">
        <div className="lean-title-row">
          <h2 id="lean-b-title" className="section">Footnote Lean B</h2>
          <span className="lean-badge">Experimental</span>
        </div>
        <div className="lean-card sq">
          <p className="small dimmed">Update Footnote to configure Lean B from the launcher.</p>
        </div>
      </section>
    );
  }

  const runCommands = async (cmds, message) => {
    setBusy(true);
    setSaveError(null);
    setPulse((p) => p + 1);
    try {
      for (const cmd of cmds) await footnote(...cmd);
      setSavedMsg(message);
      setRound((r) => r + 1);
      toast(message);
    } catch (e) {
      setSavedMsg(null);
      setSaveError(String(e));
    } finally {
      setBusy(false);
    }
  };

  const onToggle = (next) => {
    const shortTier = view.tier.label.replace(" (default)", "");
    runCommands(
      leanCommandsForToggle(next),
      next ? `Lean B enabled (${shortTier} prose)` : "Lean B turned off",
    );
  };

  const onPictoStep = (step = 1) => {
    if (!view.enabled) {
      const shortTier = view.tier.label.replace(" (default)", "");
      return runCommands(leanCommandsForPictoClick(view, step), `Lean B enabled (${shortTier} prose)`);
    }
    const nextTier = nextLeanTier(view.prose, step);
    const label = LEAN_TIERS.find((t) => t.value === nextTier)?.label ?? nextTier;
    return runCommands(leanCommandsForPictoClick(view, step), `Lean B effort set to ${label}`);
  };

  return (
    <section className="usage-lean" aria-labelledby="lean-b-title">
      <div className="lean-title-row">
        <h2 id="lean-b-title" className="section">Footnote Lean B</h2>
        <Tip tip="Adds ~500 tokens at SessionStart. Opt-in by default; docs, commits, PRs, and user text are never compressed.">
          <span className="lean-badge" tabIndex={0}>
            <Info size={12} strokeWidth={1.9} aria-hidden="true" />
            <span>Experimental</span>
          </span>
        </Tip>
      </div>
      <div className="lean-card sq">
        <div className="lean-head">
          <div className="lean-copy">
            <div className="lean-heading">Write-less rules at session start</div>
            <p className="small dimmed">{LEAN_EXCLUSION_NOTE}</p>
          </div>
          <div className="lean-controls">
            {view.locked ? (
              <span className="opt-lock" title={view.policyReason ?? "Locked by company policy"}>
                <Lock size={12} strokeWidth={2} aria-hidden="true" />
                <LeanEffortSvg activeBars={view.activeBars} pulse={0} />
                <span>{view.stateLabel}, set by your company</span>
              </span>
            ) : (
              <>
                <Switch
                  checked={view.enabled}
                  disabled={busy}
                  onChange={onToggle}
                  label="Footnote Lean B write-less rules"
                />
                <LeanEffortPicto view={view} busy={busy} pulse={pulse} onCycle={onPictoStep} />
              </>
            )}
          </div>
        </div>
        {view.locked && view.policyReason ? (
          <p className="small warn">Your company&apos;s policy: {view.policyReason}</p>
        ) : saveError ? (
          <p className="small warn" role="alert">{saveError}</p>
        ) : busy ? (
          <p className="small dimmed" role="status" aria-live="polite">Saving…</p>
        ) : savedMsg ? (
          <p className="small ok" role="status" aria-live="polite">{savedMsg}</p>
        ) : (
          <p className="small dimmed">
            {view.enabled
              ? `${view.tier.label} · ${view.tier.summary} Adds ~500 tokens to the cached session prefix.`
              : `Off by default. Turning on keeps reply prose at ${view.tier.label.replace(" (default)", "")} unless you pick another tier.`}
          </p>
        )}
      </div>
    </section>
  );
}

export default function Usage() {
  const [days, setDays] = useState(7);
  const [metric, setMetric] = useState("tokens"); // "tokens" | "cost"
  const [breakdown, setBreakdown] = useState("model"); // "model" | "day"
  const [state, setState] = useState({ loading: true });
  const [syncing, setSyncing] = useState(false);
  const reqSeqRef = useRef(0);

  const loadUsage = useCallback((sync = false) => {
    const seq = ++reqSeqRef.current;
    if (sync) setSyncing(true);
    else {
      setSyncing(false);
      setState((s) => ({ ...s, loading: true, error: null }));
    }
    const args = sync ? ["usage", "--days", String(days), "--sync-prices"] : ["usage", "--days", String(days)];
    footnote(...args).then(
      (data) => {
        if (reqSeqRef.current !== seq) return;
        setSyncing(false);
        setState({ loading: false, data });
      },
      (error) => {
        if (reqSeqRef.current !== seq) return;
        setSyncing(false);
        setState((s) => ({ ...s, loading: false, error: String(error) }));
      },
    );
    return () => {
      if (reqSeqRef.current === seq) reqSeqRef.current++;
    };
  }, [days]);

  useEffect(() => loadUsage(false), [loadUsage]);

  const data = state.data;
  const t = data?.totals ?? {};
  const allTok = sumTokens(t);
  const agents = useMemo(() => {
    const byAgent = Array.isArray(data?.by_agent) ? data.by_agent : [];
    return byAgent.slice().sort((a, b) => (metric === "cost" ? (b.api_price_usd ?? 0) - (a.api_price_usd ?? 0) : sumTokens(b) - sumTokens(a)));
  }, [data?.by_agent, metric]);
  const models = useMemo(
    () => (data?.by_model ?? []).slice().sort((a, b) => (metric === "cost" ? (b.api_price_usd ?? 0) - (a.api_price_usd ?? 0) : sumTokens(b) - sumTokens(a))),
    [data?.by_model, metric],
  );
  const byDay = useMemo(() => data?.by_day ?? [], [data?.by_day]);
  const daysDesc = useMemo(() => byDay.slice().reverse(), [byDay]);

  const lean = data?.measured_savings;
  const leanTok = lean?.total_saved_tokens_estimate ?? ((lean?.shell?.saved_tokens_estimate ?? 0) + (lean?.footnote?.saved_tokens_estimate ?? 0));
  const leanBytes = lean?.total_saved_bytes ?? 0;

  const cacheWrite = (t.cache_write_5m ?? 0) + (t.cache_write_1h ?? 0);
  const segs = allTok > 0
    ? [
        { k: "Cache read", n: t.cache_read, cost: t.cost_cache_read, color: "var(--c1)" },
        { k: "Uncached input", n: t.input, cost: t.cost_input, color: "var(--c3)" },
        { k: "Cache write", n: cacheWrite, cost: t.cost_cache_write, color: "var(--c2)" },
        { k: "Output", n: t.output, cost: t.cost_output, color: "var(--c4)" },
      ]
    : [];
  // Measured savings never reached the model, so they sit beside the processed tokens, not inside them.
  const saved = [
    { k: "Saved by Lean (shell)", n: lean?.shell?.saved_tokens_estimate ?? 0 },
    { k: "Saved by Footnote tools", n: lean?.footnote?.saved_tokens_estimate ?? 0 },
  ].filter((s) => s.n > 0);
  const barTotal = allTok + saved.reduce((a, s) => a + s.n, 0);

  const priceSource = data?.price_source;

  return (
    <div className="body usage-page">
      <div className="bar wrap">
        <Tabs value={days} options={[[1, "Past 24h"], [7, "7 days"], [30, "30 days"], [90, "90 days"]]} onChange={setDays} label="Period" />
        <Tabs value={metric} options={[["cost", "Cost"], ["tokens", "Tokens"]]} onChange={setMetric} label="Metric" />
        <span style={{ marginLeft: "auto" }}>
          <Tip tip={syncing ? "Syncing prices…" : "Sync the latest model prices from LiteLLM"} side="left">
            <button type="button" className="ic-btn" disabled={syncing} onClick={() => loadUsage(true)} aria-label="Sync prices">
              <RefreshCw size={15} strokeWidth={1.75} className={syncing ? "spin" : ""} />
            </button>
          </Tip>
        </span>
      </div>

      {state.error ? (
        <>
          <p className="empty warn" role="alert">{state.error}</p>
          <LeanBCard />
        </>
      ) : !data ? (
        <div className="usage-loading" aria-busy="true">
          <span className="sr-only" role="status">Reading usage…</span>
          <span className="skel big" />
          <LeanBCard />
        </div>
      ) : (
        <>
          <section className="usage-hero sq">
            <div className="usage-hero-left">
              <div className="usage-big">{metric === "cost" ? formatUsd(t.api_price_usd) : tokens(allTok)}</div>
              <div className="dimmed small">
                {num(t.requests)} requests · {metric === "cost" ? `${tokens(allTok)} tokens` : `${formatUsd(t.api_price_usd)} at API list prices`}
                {t.unpriced_requests > 0 && <span className="warn"> · {num(t.unpriced_requests)} unpriced</span>}
              </div>
              <ul className="usage-agents">
                {agents.map((a) => {
                  const info = agentInfo(a.agent);
                  const share = allTok > 0 ? (100 * sumTokens(a)) / allTok : 0;
                  return (
                    <li key={a.agent}>
                      <div className="ua-top">
                        <span className="ua-dot" style={{ background: info.color }} />
                        <b>{info.label}</b>
                        <span className="dimmed small">{num(a.requests)} req</span>
                        <span className="mono ua-val">{metric === "cost" ? formatUsd(a.api_price_usd) : tokens(sumTokens(a))}</span>
                      </div>
                      <div className="dimmed small ua-sub">
                        {share.toFixed(1)}% of tokens · {formatUsd(a.api_price_usd)}
                      </div>
                    </li>
                  );
                })}
              </ul>
            </div>
            <DailyChart byDay={byDay} byDayAgent={data.by_day_agent} agents={agents} metric={metric} />
          </section>

          <section className="usage-totals">
            <h2 className="section">Totals</h2>
            <div className="totals-strip sq">
              <div><span className="dimmed small">Processed tokens</span><b className="mono">{tokens(allTok)}</b></div>
              <div><span className="dimmed small">Cached input</span><b className="mono">{tokens(t.cache_read)}</b></div>
              <div><span className="dimmed small">Uncached input</span><b className="mono">{tokens(t.input)}</b></div>
              <div><span className="dimmed small">Output</span><b className="mono">{tokens(t.output)}</b></div>
              <div>
                <span className="dimmed small">Trimmed by Footnote Lean</span>
                <b className="mono ok">{tokens(leanTok)}</b>
                {leanBytes > 0 && <span className="dimmed small">{mb(leanBytes)} filtered · not priced</span>}
              </div>
            </div>
          </section>

          <LeanBCard />

          <section className="usage-limits">
            <h2 className="section">Rate limits</h2>
            {(data.limits?.current ?? []).length === 0 ? (
              <p className="dimmed small">
                No limit window open. Codex logs the share used on every turn; Claude Code logs a limit only when it is hit.
              </p>
            ) : (
              <ul className="limit-list">
                {data.limits.current.map((l) => {
                  const pct = Math.min(100, Math.max(0, l.used_percent));
                  return (
                    <li key={`${l.agent}|${l.window}`}>
                      <span className="small"><b>{agentInfo(l.agent).label}</b> <span className="dimmed">{l.window}</span></span>
                      <span
                        className="meter"
                        role="meter"
                        aria-valuemin={0}
                        aria-valuemax={100}
                        aria-valuenow={Math.round(pct)}
                        aria-valuetext={`${Math.round(pct)}%, resets in ${resetsIn(l.resets_in_minutes)}`}
                        aria-label={`${agentInfo(l.agent).label} ${l.window} limit used`}
                      >
                        <span className={pct >= 90 ? "warn-fill" : ""} style={{ width: `${pct}%` }} />
                      </span>
                      <span className="mono small">{Math.round(pct)}%</span>
                      <span className="dimmed small">resets in {resetsIn(l.resets_in_minutes)}</span>
                    </li>
                  );
                })}
              </ul>
            )}
          </section>

          {segs.length > 0 && (
            <section className="usage-types">
              <h2 className="section">Tokens by type</h2>
              <div
                className="stack-bar"
                role="img"
                aria-label={`Token share by type: ${[...segs, ...saved].map((s) => `${s.k} ${tokens(s.n)}`).join(", ")}`}
              >
                {segs.map((s) => (
                  <span key={s.k} style={{ width: `${Math.max(0.4, (100 * s.n) / barTotal)}%`, background: s.color }} title={`${s.k}: ${tokens(s.n)}`} />
                ))}
                {saved.map((s) => (
                  <span key={s.k} className="seg-saved" style={{ width: `${Math.max(0.4, (100 * s.n) / barTotal)}%` }} title={`${s.k}: ${tokens(s.n)} (measured, never sent)`} />
                ))}
              </div>
              <div className="stack-legend">
                {segs.map((s) => (
                  <span key={s.k} className="small">
                    <i style={{ background: s.color }} />
                    <span className="dimmed">{s.k}</span> <b className="mono">{tokens(s.n)}</b>
                    {s.cost != null && <span className="mono dimmed"> · {formatUsd(s.cost)}</span>}
                  </span>
                ))}
                {saved.map((s) => (
                  <span key={s.k} className="small">
                    <i className="seg-saved" />
                    <span className="dimmed">{s.k}</span> <b className="mono ok">−{tokens(s.n)}</b>
                  </span>
                ))}
              </div>
            </section>
          )}

          <section className="usage-breakdown">
            <div className="bar">
              <h2 className="section">Breakdown</h2>
              <Tabs value={breakdown} options={[["model", "Model"], ["day", "Day"]]} onChange={setBreakdown} label="Breakdown view"
                className="push" />
            </div>
            {breakdown === "model" ? (
              <table className="tbl usage-tbl">
                <thead>
                  <tr>
                    <th scope="col" style={{ width: 32 }}>#</th>
                    <th scope="col">Model</th>
                    <th scope="col" className="num">Cost</th>
                    <th scope="col" className="num">Share</th>
                    <th scope="col" className="num">Tokens</th>
                  </tr>
                </thead>
                <tbody>
                  {models.map((m, idx) => {
                    const mt = sumTokens(m);
                    const pct = allTok > 0 ? (100 * mt) / allTok : 0;
                    const maxRow = models[0] ? (metric === "cost" ? Math.max(0.01, models[0].api_price_usd ?? 0) : Math.max(1, sumTokens(models[0]))) : 1;
                    const barPct = (100 * (metric === "cost" ? (m.api_price_usd ?? 0) : mt)) / maxRow;
                    return (
                      <tr key={m.model}>
                        <td className="dimmed mono">{idx + 1}</td>
                        <td>
                          <div className="mono">{m.model}{m.unpriced_requests > 0 && <span className="warn small"> · unpriced</span>}</div>
                          <div className="inline-bar"><span style={{ width: `${Math.max(1, barPct)}%` }} /></div>
                        </td>
                        <td className="num mono">{formatUsd(m.api_price_usd)}</td>
                        <td className="num mono dimmed">{pct.toFixed(1)}%</td>
                        <td className="num mono">{tokens(mt)}</td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            ) : (
              <table className="tbl usage-tbl">
                <thead>
                  <tr>
                    <th scope="col">Day</th>
                    <th scope="col" className="num">Requests</th>
                    <th scope="col" className="num">Cache read</th>
                    <th scope="col" className="num">Output</th>
                    <th scope="col" className="num">Cost</th>
                  </tr>
                </thead>
                <tbody>
                  {daysDesc.map((d) => (
                    <tr key={d.date}>
                      <td className="mono">{shortDate(d.date)}</td>
                      <td className="num mono">{num(d.requests)}</td>
                      <td className="num mono">{tokens(d.cache_read)}</td>
                      <td className="num mono">{tokens(d.output)}</td>
                      <td className="num mono">{formatUsd(d.api_price_usd)}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            )}
          </section>

          <footer className="usage-foot">
            <span className="dimmed small">Local session counts only (no prompt text kept). Dates in UTC.</span>
            <span className="dimmed small usage-credit">
              Prices provided by{" "}
              <button type="button" className="help-link" onClick={() => openSupport("litellm")}>
                {priceSource?.name ?? "LiteLLM"}
                <ExternalLink size={11} strokeWidth={1.75} style={{ marginLeft: 3, verticalAlign: "-1px" }} />
              </button>
              {" + Footnote overrides"}
              {priceSource?.synced_at ? ` · synced ${priceSource.synced_at}` : ` · ${data.prices}`}
            </span>
          </footer>
        </>
      )}
    </div>
  );
}
