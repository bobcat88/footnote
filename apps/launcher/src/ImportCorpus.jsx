import { Database } from "lucide-react";
import { classifyImportFile } from "./corpora.js";
import { footnote } from "./data.js";
import FolderBrowser from "./FolderBrowser.jsx";
import { toast } from "./ui.jsx";

/** Attach an existing Footnote `.db` corpus or install a local signed `.fnbundle` (#135). */
export function ImportCorpus({ done, disabled }) {
  return (
    <FolderBrowser title="Import a Footnote corpus or bundle"
      opener={<><Database size={14} strokeWidth={2} /> Import .db / bundle</>}
      disabled={disabled}
      extensions={["db", "fnbundle"]}
      note="Only Footnote-indexed .db corpora and signed .fnbundle files are supported. Arbitrary SQLite databases cannot be read — use Index folder for raw documents."
      action="Import file" acting="Importing…"
      pick={async (path) => {
        const kind = classifyImportFile(path);
        if (kind === "bundle") {
          const r = await footnote("docs", "install", path);
          toast(`Installed ${r?.installed ?? path}${r?.version ? ` (${r.version})` : ""}.`);
          done?.(r);
        } else if (kind === "db") {
          const r = await footnote("corpora", "add", path);
          toast(`Added ${path.replace(/\\/g, "/").split("/").pop()} to Library.`);
          done?.(r);
        } else {
          throw new Error("Select a Footnote .db corpus or a signed .fnbundle file.");
        }
      }} />
  );
}
export default ImportCorpus;
