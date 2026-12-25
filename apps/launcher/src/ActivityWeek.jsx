// Overview "Activity this week" column (#635): a 7-day × 24-hour bubble grid. The grid is one focusable chart
// (like the Usage chart): hover a cell or use the arrow keys to read it, instead of 168 tiny tab stops.
import "./overview.css";
import { memo, useId, useLayoutEffect, useMemo, useRef, useState } from "react";
import { GRID_W, ROW_H, SLOT, buildActivityGrid, hh } from "./activityGrid.js";
import { num } from "./data.js";

const cellLabel = (row, dot, formatNum) =>
  `${row.wd} ${row.short} ${hh(dot.h)}:00: ${formatNum(dot.saved)} saved, ${formatNum(dot.recalls)} recalls${dot.busiest ? ", busiest hour" : ""}`;

export default function ActivityWeek({ activity, formatNum = num, buildGrid = buildActivityGrid }) {
  // { kind: "info" } | { kind: "cell", d, h, key?: true } | null; `key` marks keyboard moves for the live region.
  const [tip, setTip] = useState(null);
  const colRef = useRef(null);
  const tipRef = useRef(null);
  const tipId = useId();
  const grid = useMemo(() => activity ? buildGrid(activity) : null, [activity, buildGrid]);

  useLayoutEffect(() => {
    const col = colRef.current;
    const el = tipRef.current;
    if (!col || !el || !tip) return;
    const target =
      tip.kind === "info"
        ? col.querySelector(".act-info")
        : col.querySelector(`circle.h[data-d="${tip.d}"][data-h="${tip.h}"]`);
    if (!target) return;
    const box = col.getBoundingClientRect();
    const t = target.getBoundingClientRect();
    let left = t.left - box.left + t.width / 2 - el.offsetWidth / 2;
    left = Math.max(0, Math.min(left, box.width - el.offsetWidth));
    el.style.setProperty("--tx", `${Math.round(left)}px`);
    el.style.setProperty("--ty", `${Math.round(t.bottom - box.top + 8)}px`);
  }, [tip, activity]);

  const days = grid?.rows.length ?? 0;
  const startCell = () =>
    grid?.peak ? { d: grid.peak.day, h: grid.peak.hour } : { d: Math.max(0, days - 1), h: 0 };

  const onGridFocus = () => {
    if (tip?.kind !== "cell") setTip({ kind: "cell", ...startCell(), key: true });
  };

  const onGridKey = (e) => {
    if (e.key === "Escape") {
      e.preventDefault();
      setTip(null);
      return;
    }
    const cur = tip?.kind === "cell" ? tip : null;
    const { d, h } = cur ?? startCell();
    let next = null;
    if (e.key === "ArrowRight") next = cur ? [d, (h + 1) % 24] : [d, h];
    else if (e.key === "ArrowLeft") next = cur ? [d, (h + 23) % 24] : [d, h];
    else if (e.key === "ArrowDown") next = cur ? [(d + 1) % days, h] : [d, h];
    else if (e.key === "ArrowUp") next = cur ? [(d + days - 1) % days, h] : [d, h];
    else if (e.key === "Home") next = [d, 0];
    else if (e.key === "End") next = [d, 23];
    if (next) {
      e.preventDefault();
      setTip({ kind: "cell", d: next[0], h: next[1], key: true });
    }
  };

  const activeRow = tip?.kind === "cell" ? grid?.rows[tip.d] : null;
  const activeDot = activeRow ? activeRow.dots[tip.h] : null;
  const unhourlyDay = activeRow && activeRow.saved > 0 && activeRow.hourlySaved === 0;

  return (
    <aside className="feed card lit" aria-label="Activity">
      {!grid ? (
        <>
          <h2 className="section">Activity</h2>
          <span className="skel" />
        </>
      ) : (
        <div
          ref={colRef}
          className="act-col"
          onPointerLeave={() => setTip((t) => (t?.key ? t : null))}
        >
          <div className="act-top">
            <span className="act-cap">
              Activity <em>this week</em>
              <button
                type="button"
                className="act-info"
                aria-label="How to read this"
                aria-describedby={tip?.kind === "info" ? tipId : undefined}
                onPointerEnter={() => setTip({ kind: "info" })}
                onFocus={() => setTip({ kind: "info" })}
                onBlur={() => setTip(null)}
                onKeyDown={(e) => e.key === "Escape" && setTip(null)}
              >
                i
              </button>
            </span>
            <span className="act-legend">
              <span><i style={{ background: "var(--save)" }} />Saved</span>
              <span><i style={{ background: "var(--recall)" }} />Recalls</span>
            </span>
          </div>
          <div className="act-ticks" aria-hidden="true">
            {[0, 6, 12, 18].map((h) => (
              <span key={h} style={{ left: `${(h + 0.5) * SLOT}px` }}>{hh(h)}</span>
            ))}
          </div>
          <div
            className={`act-grid${tip?.kind === "cell" ? " focus" : ""}`}
            tabIndex={0}
            role="img"
            aria-label={`Activity this week: ${formatNum(grid.totals.saved)} saved, ${formatNum(grid.totals.recalls)} recalls. Hover or use arrow keys to inspect each hour.`}
            aria-describedby={tip?.kind === "cell" ? tipId : undefined}
            onFocus={onGridFocus}
            onBlur={() => setTip(null)}
            onKeyDown={onGridKey}
          >
            {grid.rows.map((row, di) => (
              <WeekRow key={row.date} row={row} di={di} litDay={tip?.kind === "cell" && tip.d === di}
                litHour={tip?.kind === "cell" ? tip.h : null} setTip={setTip} />
            ))}
          </div>
          <span className="sr-only" aria-live="polite">
            {tip?.key && activeRow && activeDot ? cellLabel(activeRow, activeDot, formatNum) : ""}
          </span>
          <div className="act-foot">
            <span><b>{formatNum(grid.totals.saved)}</b> saved</span>
            <span><b>{formatNum(grid.totals.recalls)}</b> recalls</span>
            <span><b>{formatNum(grid.totals.sessions)}</b> sessions</span>
          </div>
          <div
            ref={tipRef}
            id={tipId}
            role="tooltip"
            className={`act-tip${tip?.kind === "info" ? " prose" : ""}${tip ? " on" : ""}`}
          >
            {tip?.kind === "info" ? (
              "One dot per hour. Bigger means more happened; the colour follows the legend, blended when both."
            ) : activeRow && activeDot ? (
              <>
                {activeRow.wd} {activeRow.short} · {hh(activeDot.h)}:00
                {activeDot.busiest && <span className="k"> · busiest</span>}
                <br />
                <span className="s">
                  {unhourlyDay ? `${formatNum(activeRow.saved)} saved that day` : `${formatNum(activeDot.saved)} saved`}
                </span>
                {" · "}
                <span className="r">{formatNum(activeDot.recalls)} recalls</span>
              </>
            ) : null}
          </div>
        </div>
      )}
      {activity?.most_used?.length > 0 && (
        <>
          <h2 className="section" style={{ marginTop: 8 }}>Most recalled</h2>
          {activity.most_used.slice(0, 6).map((m) => (
            <div className="ev" key={m.id}>
              <span className="mono id">#{m.id}</span>
              <div title={m.memory?.text ?? ""}>
                {m.memory ? <span className="clamp">{m.memory.text}</span> : <span className="dimmed">no longer in memory</span>}
                <span className="dimmed">{formatNum(m.times)} times{m.memory?.scope ? ` · ${m.memory.scope}` : ""}</span>
              </div>
            </div>
          ))}
        </>
      )}
    </aside>
  );
}

// Hovering lights a day and an hour: every row sees the hour change, but only the dots whose look changes render.
const WeekRow = memo(function WeekRow({ row, di, litDay, litHour, setTip }) {
  return (
    <>
      <div className={`act-day${row.today ? " today" : ""}`} aria-hidden="true">{row.wd}</div>
      <svg width={GRID_W} height={ROW_H} aria-hidden="true">
        {row.dots.map((dot) => (
          <Dot key={dot.h} dot={dot} di={di} lit={litDay || litHour === dot.h} active={litDay && litHour === dot.h} setTip={setTip} />
        ))}
      </svg>
    </>
  );
});

const Dot = memo(function Dot({ dot, di, lit, active, setTip }) {
  return (
    <g onPointerEnter={() => setTip({ kind: "cell", d: di, h: dot.h })}>
      <rect className="act-hit" x={dot.cx - SLOT / 2} y={0} width={SLOT} height={ROW_H} fill="transparent" />
      <circle
        className={`h${lit ? " on" : ""}${active ? " active" : ""}`}
        data-d={di}
        data-h={dot.h}
        cx={dot.cx}
        cy={dot.cy}
        r={dot.r}
        fill={dot.fill}
      />
      {dot.busiest && <circle className="act-ring" cx={dot.cx} cy={dot.cy} r={dot.ringR} />}
    </g>
  );
});
