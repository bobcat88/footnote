import { HardDrive } from "lucide-react";
import { browseFolders, footnote } from "./data.js";
import FolderBrowser from "./FolderBrowser.jsx";

/** Install an engine plugin from a local file (#388), for machines without network access. Nothing is downloaded: the
 * engine checks the file's Ed25519 signature (`<file>.sig` beside it) and SHA-256 before it places the file. */
export function InstallPluginFile({ id, name, disabled, done, run = footnote, listFolders = browseFolders }) {
  return (
    <FolderBrowser title={`Install ${name ?? id} from a file`}
      opener={<><HardDrive size={13} strokeWidth={1.9} aria-hidden="true" /> From file…</>}
      openerLabel={`Install ${name ?? id} from a local file`}
      openerTip="Install from a file on this computer, without network access"
      disabled={disabled}
      extensions={["dll", "so", "dylib"]}
      listFolders={listFolders}
      note="Pick the plugin file from a Footnote release. Its signature must sit beside it as <file>.sig (for example ggml-vulkan.dll.sig) and is picked up automatically. Footnote checks the Ed25519 signature by a pinned release key and the SHA-256 before the file is used; nothing is downloaded."
      action="Install this file" acting="Checking signature…"
      pick={async (path) => {
        const r = await run("plugins", "install", id, "--yes", "--from", path);
        done?.(r, path);
      }} />
  );
}
export default InstallPluginFile;
