import { useEffect, useId, useRef, useState } from "react";
import { Box, ChevronRight, Database, Folder, FolderGit2, FolderPlus, HardDrive, House, Package, X } from "lucide-react";
import { classifyImportFile } from "./corpora.js";
import { browseFolders, footnote, mb, num } from "./data.js";
import { Scroll, Tip, clip, toast } from "./ui.jsx";

// The app's own folder browser instead of the Windows dialog (22 Nov 2026). One level at a time: the drives, then folders by
// name (a git repository is marked). Add project / Index folder pick the folder you are in; Import model / corpus pick a file.

export default function AddProject({ refresh }) {
  return (
    <Browser title="Add a project folder" opener={<><FolderPlus size={15} strokeWidth={2} /> Add project</>} openerClass="add-project"
      action="Add this folder" acting="Adding…"
      pick={async (path) => {
        const r = await footnote("projects", "add", path);
        toast(`Added ${r?.name ?? path}.`);
        refresh?.();
      }} />
  );
}

/** Index a local folder offline into a Footnote corpus and register it (#135). */
export function IndexLocalFolder({ done, disabled }) {
  return (
    <Browser title="Index a local folder"
      opener={<><FolderPlus size={14} strokeWidth={2} /> Index folder</>}
      disabled={disabled}
      note="Indexes Markdown, text, PDF, Office and image files locally into a Footnote corpus. Works completely offline."
      action="Index this folder" acting="Indexing…"
      pick={async (path) => {
        const r = await footnote("corpora", "index", path);
        const total = Number(r?.indexed ?? 0) + Number(r?.unchanged ?? 0);
        toast(`Indexed ${num(total)} ${total === 1 ? "file" : "files"} from ${r?.name ?? path}.`);
        done?.(r);
      }} />
  );
}

/** Attach an existing Footnote `.db` corpus or install a local signed `.fnbundle` (#135). */
export function ImportCorpus({ done, disabled }) {
  return (
    <Browser title="Import a Footnote corpus or bundle"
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

/** Load a GGUF model (#556): the browser shows folders and `.gguf` files; the engine checks and copies the chosen one. A
 * measured model's card opens it too, with its own `opener` and accessible `label`. */
export function ImportGguf({ done, disabled, opener = "Load a GGUF model…", label }) {
  return (
    <Browser title="Load a GGUF model" opener={opener} label={label} disabled={disabled} gguf
      note="Footnote checks that the file is an embedding model and copies it into its models folder. The original stays where it is."
      action="Load this model" acting="Checking and copying…"
      pick={async (path) => {
        const r = await footnote("models", "import", path);
        toast(`Loaded ${r?.name ?? path}.`);
        done?.(r);
      }} />
  );
}

/** The browser dialog. Without `gguf` or `extensions`, the folder you are in is the pick; otherwise the selected file is. */
function Browser({ title, opener, label, openerClass = "", disabled, gguf, extensions, note, action, acting, pick }) {
  const dialog = useRef(null);
  const id = `picker-title${useId().replace(/[^a-zA-Z0-9_-]/g, "")}`;
  const [at, setAt] = useState(null); // the listing shown: { path, parent, drives, folders, files, git }
  const [chosen, setChosen] = useState(null); // with file mode: the selected file's path
  const [error, setError] = useState(null);
  const [busy, setBusy] = useState(false);

  const browseOpts = Array.isArray(extensions) && extensions.length > 0 ? extensions : Boolean(gguf);
  const pickingFile = Boolean(browseOpts);

  const go = (path) => {
    setError(null);
    setChosen(null);
    browseFolders(path, browseOpts).then(setAt, (e) => setError(String(e)));
  };
  const open = () => {
    dialog.current?.showModal();
    browseFolders(null, browseOpts).then((root) => (root.home ? go(root.home) : setAt(root)), (e) => setError(String(e)));
  };
  const close = () => dialog.current?.close();
  const target = pickingFile ? chosen : at?.path;
  const run = async () => {
    if (!target) return;
    setBusy(true);
    try {
      await pick(target);
      close();
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };
  useEffect(() => {
    const d = dialog.current;
    const onClose = () => { setAt(null); setChosen(null); setError(null); };
    d?.addEventListener("close", onClose);
    return () => d?.removeEventListener("close", onClose);
  }, []);

  // `D:/Projets/Footnote` -> ["D:/", "D:/Projets", "D:/Projets/Footnote"], each a step of the path bar.
  const steps = at?.path
    ? at.path.replace(/\/+$/, "").split("/").reduce((acc, part, i) => {
        const prev = acc[i - 1]?.path;
        acc.push({ name: part, path: i === 0 ? `${part}/` : `${prev.replace(/\/$/, "")}/${part}` });
        return acc;
      }, [])
    : [];
  const files = at?.files ?? [];

  return (
    <>
      <button type="button" className={`btn ${openerClass}`.trim()} onClick={open} disabled={disabled} aria-label={label}>{opener}</button>
      <dialog ref={dialog} className="picker lglass sq" aria-labelledby={id}>
        <header className="picker-head">
          <h2 id={id}>{title}</h2>
          <button type="button" className="mw-btn" onClick={close} aria-label="Close"><X size={14} strokeWidth={2} /></button>
        </header>
        <div className="picker-drives">
          {at?.drives?.map((d) => (
            <Tip key={d} tip={`Drive ${d}`}>
              <button type="button" className={`drive-btn${at.path?.startsWith(d) ? " on" : ""}`} onClick={() => go(d)} aria-label={`Drive ${d}`}>
                <HardDrive size={13} strokeWidth={1.9} /> {d.replace(/[:/]+$/, "")}
              </button>
            </Tip>
          ))}
          {at?.home && (
            <Tip tip="Your user folder">
              <button type="button" className="drive-btn" onClick={() => go(at.home)} aria-label="Your user folder"><House size={13} strokeWidth={1.9} /></button>
            </Tip>
          )}
        </div>
        <nav className="picker-path" aria-label="Path">
          {steps.map((s, i) => (
            <span key={s.path}>
              {i > 0 && <ChevronRight size={12} strokeWidth={2} aria-hidden="true" />}
              <button type="button" onClick={() => go(s.path)} aria-current={i === steps.length - 1 ? "location" : undefined}>
                {clip(s.name, 28)}
              </button>
            </span>
          ))}
        </nav>
        {note && <p className="dimmed small picker-note">{note}</p>}
        {error && <p className="warn small" role="alert">{error}</p>}
        <Scroll compact className="picker-list">
          {!at ? <span className="skel" /> : at.folders.length + files.length === 0 ? (
            <p className="dimmed small picker-empty">
              {!at.path
                ? "Pick a drive."
                : pickingFile
                  ? (gguf ? "No folders or .gguf files inside." : "No folders or .db / .fnbundle files inside.")
                  : "No folders inside."}
            </p>
          ) : (
            <ul role="list">
              {at.folders.map((f) => (
                <li key={f.path}>
                  <button type="button" className="picker-row" onClick={() => go(f.path)}>
                    {f.git ? <FolderGit2 size={15} strokeWidth={1.9} className="git" /> : <Folder size={15} strokeWidth={1.9} />}
                    <span className="picker-name">{f.name}</span>
                    <ChevronRight size={14} strokeWidth={2} className="picker-chev" />
                  </button>
                </li>
              ))}
              {files.map((f) => {
                const lower = f.name.toLowerCase();
                const FileIcon = lower.endsWith(".fnbundle") ? Package : lower.endsWith(".db") ? Database : Box;
                return (
                  <li key={f.path}>
                    <button type="button" className={`picker-row${chosen === f.path ? " on" : ""}`} aria-pressed={chosen === f.path}
                      onClick={() => setChosen(f.path)}>
                      <FileIcon size={15} strokeWidth={1.9} className="git" />
                      <span className="picker-name">{f.name}</span>
                      <span className="dimmed small mono">{mb(f.bytes)}</span>
                    </button>
                  </li>
                );
              })}
            </ul>
          )}
        </Scroll>
        <footer className="picker-foot">
          <span className="picker-current mono small">
            {!pickingFile && at?.git && <FolderGit2 size={13} strokeWidth={1.9} className="git" />}
            {target ? clip(target, 52) : pickingFile ? (gguf ? "Select a .gguf file" : "Select a .db or .fnbundle file") : "–"}
          </span>
          <button type="button" className="btn" onClick={close}>Cancel</button>
          <button type="button" className="btn primary" onClick={run} disabled={!target || busy}>
            {busy ? acting : action}
          </button>
        </footer>
      </dialog>
    </>
  );
}
