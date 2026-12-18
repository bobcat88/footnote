import { corpusName, corpusState } from "./corpora.js";
import { BuildIndex, IndexCell } from "./DocRow.jsx";
import { PathPill, Tip, Trash, clip } from "./ui.jsx";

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

export default FolderRow;
