import { Folder } from "lucide-react";
import { footnote } from "./data.js";
import FolderBrowser from "./FolderBrowser.jsx";
import { toast } from "./ui.jsx";

/** Choose where newly indexed local folder corpora are stored (`library.corpora_dir`, #123). */
export function ChooseCorporaDir({ currentDir, disabled, onChanged }) {
  return (
    <FolderBrowser
      title="Choose corpora storage folder"
      opener={<><Folder size={13} strokeWidth={1.9} /> Change folder</>}
      openerClass="btn-sm"
      disabled={disabled}
      note={currentDir
        ? `Folder databases indexed locally will be saved here (currently ${currentDir}).`
        : "Folder databases indexed locally will be saved in this directory."}
      action="Use this folder"
      acting="Saving…"
      pick={async (path) => {
        await footnote("config", "set", "library.corpora_dir", path);
        toast(`Local corpora storage set to ${path}.`);
        onChanged?.(path);
      }}
    />
  );
}
export default ChooseCorporaDir;
