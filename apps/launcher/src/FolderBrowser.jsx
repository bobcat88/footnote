import "./picker.css";
import { useEffect, useId, useLayoutEffect, useRef, useState } from "react";
import { Box, ChevronRight, Database, Folder, FolderGit2, HardDrive, House, Package, X } from "lucide-react";
import { browseFolders, mb } from "./data.js";
import { Scroll, Tip, clip } from "./ui.jsx";

export function createPickerSession() {
  let generation = 0;
  return {
    reset() { generation += 1; },
    async run(pick, close, error, done) {
      const current = generation;
      try {
        await pick();
        if (current === generation) close();
      } catch (e) {
        if (current === generation) error(e);
      } finally {
        if (current === generation) done();
      }
    },
  };
}

/** The browser dialog. Without `gguf` or `extensions`, the folder you are in is the pick; otherwise the selected file is. */
export default function FolderBrowser({ title, opener, label, openerLabel, openerTip, openerVariant = "btn", openerClass = "", disabled, gguf, extensions, note, action, acting, pick, listFolders = browseFolders }) {
  const dialog = useRef(null);
  const browseGen = useRef(0);
  const session = useRef(null);
  if (!session.current) session.current = createPickerSession();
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
    listFolders(path, browseOpts).then(
      (data) => { if (gen === browseGen.current) setAt(data); },
      (e) => { if (gen === browseGen.current) setError(String(e)); },
    );
  };
  const open = () => {
    session.current.reset();
    const gen = ++browseGen.current;
    setIsOpen(true);
    listFolders(null, browseOpts).then(
      (root) => {
        if (gen !== browseGen.current) return;
        if (root.home) go(root.home);
        else setAt(root);
      },
      (e) => { if (gen === browseGen.current) setError(String(e)); },
    );
  };
  const close = () => {
    session.current.reset();
    dialog.current?.close();
  };
  const target = pickingFile ? chosen : at?.path;
  const run = async () => {
    if (!target) return;
    setBusy(true);
    await session.current.run(() => pick(target), close, (e) => setError(String(e)), () => setBusy(false));
  };
  useLayoutEffect(() => {
    const d = dialog.current;
    if (isOpen && d && !d.open) d.showModal();
  }, [isOpen]);
  useEffect(() => {
    const d = dialog.current;
    const onClose = () => {
      browseGen.current += 1;
      session.current.reset();
      setIsOpen(false);
      setAt(null);
      setChosen(null);
      setError(null);
      setBusy(false);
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
            {busy && <p className="dimmed small picker-note" role="status">Closing this window won't stop the current operation.</p>}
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

