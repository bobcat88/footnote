import { useEffect, useId, useLayoutEffect, useRef, useState } from "react";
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

/** Index a local folder offline into the configured or policy corpora directory (#123, #135). */
export function IndexLocalFolder({ onStart, done, disabled, busy, corporaDir, corporaDirLocked }) {
  const where = corporaDir ? ` into ${corporaDir}` : "";
  const tip = busy
    ? "Indexing local folder…"
    : `Pick a local folder to index offline${where}${corporaDirLocked ? " (company policy)" : ""}`;
  return (
    <Browser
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

/** Choose where newly indexed local folder corpora are stored (`library.corpora_dir`, #123). */
export function ChooseCorporaDir({ currentDir, disabled, onChanged }) {
  return (
    <Browser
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

/** Install an engine plugin from a local file (#388), for machines without network access. Nothing is downloaded: the
 * engine checks the file's Ed25519 signature (`<file>.sig` beside it) and SHA-256 before it places the file. */
export function InstallPluginFile({ id, name, disabled, done }) {
  return (
    <Browser title={`Install ${name ?? id} from a file`}
      opener={<><HardDrive size={13} strokeWidth={1.9} aria-hidden="true" /> From file…</>}
      openerLabel={`Install ${name ?? id} from a local file`}
      openerTip="Install from a file on this computer, without network access"
      disabled={disabled}
      extensions={["dll", "so", "dylib"]}
      note="Pick the plugin file from a Footnote release. Its signature must sit beside it as <file>.sig (for example ggml-vulkan.dll.sig) and is picked up automatically. Footnote checks the Ed25519 signature by a pinned release key and the SHA-256 before the file is used; nothing is downloaded."
      action="Install this file" acting="Checking signature…"
      pick={async (path) => {
        const r = await footnote("plugins", "install", id, "--yes", "--from", path);
        done?.(r, path);
      }} />
  );
}

/** The browser dialog. Without `gguf` or `extensions`, the folder you are in is the pick; otherwise the selected file is. */
function Browser({ title, opener, label, openerLabel, openerTip, openerVariant = "btn", openerClass = "", disabled, gguf, extensions, note, action, acting, pick }) {
  const dialog = useRef(null);
  const browseGen = useRef(0);
  const id = `picker-title${useId().replace(/[^a-zA-Z0-9_-]/g, "")}`;
  const [isOpen, setIsOpen] = useState(false);
  const [at, setAt] = useState(null); // the listing shown: { path, parent, drives, folders, files, git }
  const [chosen, setChosen] = useState(null); // with file mode: the selected file's path
  const [error, setError] = useState(null);
  const [busy, setBusy] = useState(false);

  const browseOpts = Array.isArray(extensions) && extensions.length > 0 ? extensions : Boolean(gguf);
  const pickingFile = Boolean(browseOpts);

  const go = (path) => {
    const gen = ++browseGen.current;
    setError(null);
    setChosen(null);
    browseFolders(path, browseOpts).then(
      (data) => { if (gen === browseGen.current) setAt(data); },
      (e) => { if (gen === browseGen.current) setError(String(e)); },
    );
  };
  const open = () => {
    const gen = ++browseGen.current;
    setIsOpen(true);
    browseFolders(null, browseOpts).then(
      (root) => {
        if (gen !== browseGen.current) return;
        if (root.home) go(root.home);
        else setAt(root);
      },
      (e) => { if (gen === browseGen.current) setError(String(e)); },
    );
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
  useLayoutEffect(() => {
    const d = dialog.current;
    if (isOpen && d && !d.open) d.showModal();
  }, [isOpen]);
  useEffect(() => {
    const d = dialog.current;
    const onClose = () => {
      browseGen.current += 1;
      setIsOpen(false);
      setAt(null);
      setChosen(null);
      setError(null);
    };
    d?.addEventListener("close", onClose);
    return () => d?.removeEventListener("close", onClose);
  }, []);

  // `D:/Projets/Footnote` -> ["D:/", "D:/Projets", "D:/Projets/Footnote"], each a step of the path bar.
  const steps = isOpen && at?.path
    ? at.path.replace(/\/+$/, "").split("/").reduce((acc, part, i) => {
        const prev = acc[i - 1]?.path;
        acc.push({ name: part || "/", path: i === 0 ? `${part}/` : `${prev.replace(/\/$/, "")}/${part}` });
        return acc;
      }, [])
    : [];
  const files = at?.files ?? [];

  const btn = (
    <button
      type="button"
      className={openerVariant ? `${openerVariant} ${openerClass}`.trim() : openerClass}
      onClick={open}
      disabled={disabled}
      aria-label={openerLabel ?? label}
    >
      {opener}
    </button>
  );

  return (
    <>
      {openerTip ? <Tip tip={openerTip}>{btn}</Tip> : btn}
      <dialog ref={dialog} className="picker lglass sq" aria-labelledby={id}>
        {isOpen && (
          <>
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
                      ? `No folders or ${Array.isArray(extensions) && extensions.length ? extensions.map((e) => `.${e}`).join(" / ") : ".gguf"} files inside.`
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
          </>
        )}
      </dialog>
    </>
  );
}
