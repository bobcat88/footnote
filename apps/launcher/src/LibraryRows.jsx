// Library rows (#425): a doc site or a folder corpus, with its Index column and Build index just before Trash. Kept apart
// from Library.jsx so `libraryRows.test.js` can render them.
import { useId } from "react";
import { quarantinedCount } from "./autoDocs.js";
import { canBuildIndex, corpusName, corpusState, indexState } from "./corpora.js";
import { mb, num, shortDate } from "./data.js";
import { PathPill, Tip, Trash, clip } from "./ui.jsx";

const pct = (d) => (d.total ? Math.floor((100 * d.done) / d.total) : null);

export function DocState({ d, paused }) {
  const p = pct(d);
  const q = quarantinedCount(d);
  const qPages = d.quarantined_pages ?? [];
  const qTip = qPages.length
    ? `${num(q)} ${q === 1 ? "page" : "pages"} quarantined: ${qPages.slice(0, 3).map((x) => `${x.url} (${x.reason})`).join("; ")}${qPages.length > 3 ? ` +${qPages.length - 3} more` : ""}`
    : `${num(q)} ${q === 1 ? "page" : "pages"} quarantined and excluded from search`;
  const badge = q > 0 && (
    <Tip tip={qTip}>
      <span className="state-dot warn">{num(q)} quarantined</span>
    </Tip>
  );
  let main;
  if (d.state === "ready") main = <span className="state-dot">Ready</span>;
  else if (d.state === "queued") main = <span className="state-dot idle">{paused ? "Paused" : "Queued"}</span>;
  else if (d.state === "embedding" || String(d.state).startsWith("embedding "))
    main = (
      <span className="doc-progress">
        <span className="shimmer">{p != null ? `${p} %` : "Embedding"}</span>
        {p != null && <progress value={d.done} max={d.total} aria-label={`${d.site} embedding ${p} %`} />}
      </span>
    );
  else main = <span className="state-dot idle">{p != null ? `Paused at ${p} %` : "Keyword only"}</span>;
  return q > 0 ? <span className="doc-progress">{main}{badge}</span> : main;
}

/** The Index column (#425): the keyword search index's state, explained in its tooltip. */
export function IndexCell({ index, building }) {
  const st = indexState(index, building);
  return (
    <Tip tip={st.tip}>
      <span className={`state-dot index-state${st.tone ? ` ${st.tone}` : ""}`}>
        <span className="sr-only">Search index: </span>
        {st.tone === "busy" ? <span className="shimmer">{st.label}</span> : st.label}
      </span>
    </Tip>
  );
}

/** Build index (#425): sits just before the row's Trash. Spins while the engine builds; off while the row is busy,
 * crawled or already building. */
export function BuildIndex({ what, index, building, busy, crawling, onBuild }) {
  const can = canBuildIndex(index, { building, busy, crawling });
  const reasonId = useId();
  const st = indexState(index, building);
  const tip = building || index === "building"
    ? "Building the search index…"
    : busy
      ? "Being removed"
      : crawling
      ? "Being crawled or indexed: build the search index when it ends"
      : index == null
        ? "This corpus has no search index to build"
        : `${st.tip} Click to build it now.`;
  // Off stays focusable (`aria-disabled`, clicks ignored), so keyboard and screen-reader users reach the reason.
  return (
    <>
      <Tip tip={tip}>
        <button type="button" className={`idx-btn${building ? " busy" : ""}`} aria-disabled={!can || undefined}
          aria-label={building ? `Building search index for ${what}` : `Build search index for ${what}`}
          aria-describedby={reasonId} aria-busy={building || undefined}
          onClick={(e) => {
            e.stopPropagation();
            if (can) onBuild();
          }}>
          <svg viewBox="0 0 24 24" width="15" height="15" aria-hidden="true" fill="none" stroke="currentColor" strokeWidth="1.8"
            strokeLinecap="round" strokeLinejoin="round">
            <g className="spin"><path d="M20 12a8 8 0 1 1-2.34-5.66" /><path d="M20 4.5v4.2h-4.2" /></g>
          </svg>
        </button>
      </Tip>
      <span id={reasonId} hidden>{tip}</span>
    </>
  );
}

export function DocRow({ d, paused, busy, building, crawling, onRemove, onBuild }) {
  const users = d.used_by ?? [];
  return (
    <li className="line-row surface sq lit">
      <span className="cell-name">{d.site}</span>
      <span className="cell-dim mono">{clip(d.version, 12)}</span>
      <DocState d={d} paused={paused} />
      {d.used_by && (
        <Tip tip={users.length ? users.join(", ") : null}>
          <span className="cell-dim">{users.length ? `${users.length} ${users.length === 1 ? "project" : "projects"}` : "–"}</span>
        </Tip>
      )}
      <IndexCell index={d.index} building={building} />
      <span className="num-r mono small">{d.pages != null ? num(d.pages) : "–"}</span>
      <span className="num-r mono small">{d.bytes != null ? mb(d.bytes) : "–"}</span>
      <span className="num-r mono small dimmed">
        {d.modified_unix ? shortDate(new Date(d.modified_unix * 1000).toISOString().slice(0, 10)) : "–"}
      </span>
      <span className="row-actions">
        <BuildIndex what={`${d.site} ${d.version}`} index={d.index} building={building} busy={busy} crawling={crawling}
          onBuild={() => onBuild(d)} />
        <Trash what={`${d.site} ${d.version}`} busy={busy} disabled={building || d.index === "building"} onConfirm={() => onRemove(d)} />
      </span>
    </li>
  );
}

/** One of "Your corpora" (#425: Index column, Build index just before Trash). */
export function FolderRow({ c, busy, building, crawling, onRemove, onBuild }) {
  const name = corpusName(c.path);
  const st = corpusState(c);
  return (
    <li className="line-row surface sq lit">
      <Tip tip={name.length > 32 ? name : null}><span className="cell-name">{clip(name, 32)}</span></Tip>
      <span><PathPill path={c.path} keep={2} missing={c.exists === false} /></span>
      <Tip tip={st.tip}><span className={`state-dot${st.tone ? ` ${st.tone}` : ""}`}>{st.label}</span></Tip>
      <IndexCell index={c.index} building={building} />
      <span className="row-actions">
        <BuildIndex what={name} index={c.index} building={building} busy={busy} crawling={crawling} onBuild={onBuild} />
        <Trash what={name} busy={busy} disabled={building || c.index === "building"} onConfirm={onRemove} />
      </span>
    </li>
  );
}
