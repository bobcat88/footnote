import { footnote } from "./data.js";
import FolderBrowser from "./FolderBrowser.jsx";
import { toast } from "./ui.jsx";

/** Load a GGUF model (#556): the browser shows folders and `.gguf` files; the engine checks and copies the chosen one. A
 * measured model's card opens it too, with its own `opener` and accessible `label`. */
export function ImportGguf({ done, disabled, opener = "Load a GGUF model…", label }) {
  return (
    <FolderBrowser title="Load a GGUF model" opener={opener} label={label} disabled={disabled} gguf
      note="Footnote checks that the file is an embedding model and copies it into its models folder. The original stays where it is."
      action="Load this model" acting="Checking and copying…"
      pick={async (path) => {
        const r = await footnote("models", "import", path);
        toast(`Loaded ${r?.name ?? path}.`);
        done?.(r);
      }} />
  );
}
export default ImportGguf;
