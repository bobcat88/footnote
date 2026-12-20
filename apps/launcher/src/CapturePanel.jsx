import { Brain, Check, CircleAlert, CornerDownLeft, FolderGit2, Globe, Tag } from "lucide-react";
import { handleRovingKey } from "./Palette.jsx";
import { MAX_MEMORY_TEXT_LEN, MEMORY_KINDS } from "./palette.js";
import { clip } from "./ui.jsx";

export function CapturePanel({ projects, scope, setScope, kind, setKind, parsed, saving, saved, error, onSave, onOpenMemory }) {
  const scopes = ["global", ...projects.slice(0, 6)];
  const activeScope = parsed.scope;
  const charCount = parsed.text.length;
  return (
    <div className="pal-capture">
      <div className="pal-cap-row">
        <span className="pal-cap-lbl">Scope</span>
        <div
          className="pal-chips"
          role="radiogroup"
          aria-label="Memory scope"
          onKeyDown={(e) => handleRovingKey(e, scopes, scopes.includes(activeScope) ? activeScope : scopes[0], setScope, '[role="radio"]')}
        >
          {scopes.map((s, i) => {
            const selected = activeScope === s;
            const focusable = selected || (!scopes.includes(activeScope) && i === 0);
            return (
              <button
                key={s}
                type="button"
                role="radio"
                aria-checked={selected}
                tabIndex={focusable ? 0 : -1}
                className={`pal-chip${selected ? " on" : ""}`}
                onClick={() => setScope(s)}
              >
                {s === "global" ? <Globe size={12} strokeWidth={1.9} aria-hidden="true" /> : <FolderGit2 size={12} strokeWidth={1.9} aria-hidden="true" />}
                <span>{s === "global" ? "Global" : s}</span>
              </button>
            );
          })}
          {!scopes.includes(activeScope) && (
            <span className="pal-chip on" aria-label={`Inline scope ${activeScope}`}>
              <FolderGit2 size={12} strokeWidth={1.9} aria-hidden="true" />
              <span>{activeScope}</span>
            </span>
          )}
        </div>
      </div>

      <div className="pal-cap-row">
        <span className="pal-cap-lbl">Kind</span>
        <div
          className="pal-chips"
          role="radiogroup"
          aria-label="Memory kind"
          onKeyDown={(e) => handleRovingKey(e, MEMORY_KINDS.map((k) => k.id), parsed.kind, setKind, '[role="radio"]')}
        >
          {MEMORY_KINDS.map((k) => {
            const selected = parsed.kind === k.id;
            return (
              <button
                key={k.id}
                type="button"
                role="radio"
                aria-checked={selected}
                tabIndex={selected ? 0 : -1}
                className={`pal-chip${selected ? " on" : ""}`}
                title={k.hint}
                onClick={() => setKind(k.id)}
              >
                <span>{k.label}</span>
              </button>
            );
          })}
        </div>
      </div>

      <div className="pal-cap-preview">
        <div className="pal-cap-meta">
          <span className="pal-tag-pill mono">{parsed.kind}</span>
          <span className="pal-tag-pill mono">{activeScope}</span>
          {parsed.tags.map((t) => (
            <span key={t} className="pal-tag-pill mono">
              <Tag size={11} strokeWidth={2} aria-hidden="true" />#{t}
            </span>
          ))}
          {charCount > 0 && (
            <span className={`pal-chars mono${charCount > MAX_MEMORY_TEXT_LEN ? " warn" : ""}`}>
              {charCount}/{MAX_MEMORY_TEXT_LEN}
            </span>
          )}
        </div>
        <p className={`pal-cap-text${parsed.text ? "" : " dimmed"}`}>
          {parsed.text || "Type one clear sentence above. Use @project for scope, #tag for tags, or fix:/pref: for kind."}
        </p>
        <div className="pal-cap-actions">
          <button
            type="button"
            className="btn primary pal-save-btn"
            disabled={saving || !parsed.valid}
            aria-busy={saving || undefined}
            onClick={onSave}
          >
            {saving ? "Saving…" : "Save memory"}
            <kbd className="pal-kbd">↵</kbd>
          </button>
        </div>
      </div>

      {error && (
        <div className="pal-banner warn" role="alert">
          <CircleAlert size={14} strokeWidth={2} aria-hidden="true" />
          <span>{error}</span>
        </div>
      )}

      {saved && (
        <div className="pal-banner ok" role="status">
          <Check size={14} strokeWidth={2.2} aria-hidden="true" />
          <span className="pal-banner-txt">
            {saved.duplicate
              ? `Already saved in ${saved.scope}.`
              : `Saved${saved.id ? ` #${saved.id}` : ""} to ${saved.scope} (${saved.kind}).`}
          </span>
          <button type="button" className="help-link pal-banner-link" onClick={onOpenMemory}>
            Open Memory
          </button>
        </div>
      )}
    </div>
  );
}

export default CapturePanel;
