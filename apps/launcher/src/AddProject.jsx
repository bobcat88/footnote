import { FolderPlus } from "lucide-react";
import { footnote } from "./data.js";
import FolderBrowser from "./FolderBrowser.jsx";
import { toast } from "./ui.jsx";

export default function AddProject({ refresh }) {
  return (
    <FolderBrowser title="Add a project folder" opener={<><FolderPlus size={15} strokeWidth={2} /> Add project</>} openerClass="add-project"
      action="Add this folder" acting="Adding…"
      pick={async (path) => {
        const r = await footnote("projects", "add", path);
        toast(`Added ${r?.name ?? path}.`);
        refresh?.();
      }} />
  );
}
