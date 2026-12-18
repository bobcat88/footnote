import { footnote, num } from "./data.js";
import FolderBrowser from "./FolderBrowser.jsx";
import { toast } from "./ui.jsx";

/** Index a local folder offline into the configured or policy corpora directory (#123, #135). */
export function IndexLocalFolder({ onStart, done, disabled, busy, corporaDir, corporaDirLocked }) {
  const where = corporaDir ? ` into ${corporaDir}` : "";
  const tip = busy
    ? "Indexing local folder…"
    : `Pick a local folder to index offline${where}${corporaDirLocked ? " (company policy)" : ""}`;
  return (
    <FolderBrowser
      title="Index a local folder"
      opener={
        <>
          <span className="stat-ic" aria-hidden="true">
            <svg className="index-folder-svg" viewBox="0 0 16 16" width="13" height="13" fill="none" stroke="currentColor" strokeWidth="1.55" strokeLinecap="round" strokeLinejoin="round">
              <path d="M2.2 4.3a1.2 1.2 0 0 1 1.2-1.2h3l1.3 1.4h4.9a1.2 1.2 0 0 1 1.2 1.2v6.1a1.2 1.2 0 0 1-1.2 1.2H3.4a1.2 1.2 0 0 1-1.2-1.2Z" />
              <g className="g-plus">
                <path d="M8 6.9v3.6M6.2 8.7h3.6" />
              </g>
            </svg>
          </span>
          <span>{busy ? "Indexing…" : "Index folder"}</span>
        </>
      }
      openerVariant=""
      openerClass={`stat index-folder-stat${busy ? " busy" : ""}`}
      openerLabel={busy ? "Indexing local folder" : "Index a local folder"}
      openerTip={tip}
      disabled={disabled || busy}
      note={`Indexes Markdown, text, PDF, Office and image files locally${where}${corporaDirLocked ? " (company policy)" : ""}. Works completely offline.`}
      action="Index this folder"
      acting="Starting…"
      pick={async (path) => {
        if (onStart) {
          onStart(path);
          return;
        }
        const r = await footnote("corpora", "index", path);
        const total = Number(r?.indexed ?? 0) + Number(r?.unchanged ?? 0);
        toast(`Indexed ${num(total)} ${total === 1 ? "file" : "files"} from ${r?.name ?? path}.`);
        done?.(r);
      }}
    />
  );
}
export default IndexLocalFolder;
