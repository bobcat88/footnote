import { useCallback, useEffect, useId, useMemo, useRef, useState } from "react";
import {
  ArrowUpRight,
  BookOpen,
  Brain,
  Check,
  CircleAlert,
  Copy,
  CornerDownLeft,
  FolderGit2,
  GitFork,
  Globe,
  Inbox,
  Plus,
  Search as SearchIcon,
  Sparkles,
  Tag,
  X,
} from "lucide-react";
import { closePalette, footnote, inApp, rememberMemory, reportReady, showMain } from "./data.js";
import {
  MAX_MEMORY_TEXT_LEN,
  MAX_QUERY_LEN,
  MEMORY_KINDS,
  PALETTE_SHORTCUT_LABEL,
  SEARCH_FILTERS,
  detectCapturePrefix,
  filterQuickActions,
  flattenFindResults,
  formatResultCopy,
  moveSelection,
  parseCaptureInput,
  parsePaletteParams,
} from "./palette.js";

const PRODUCT_META = {
  memory: { label: "Memory", Icon: Brain },
  library: { label: "Library", Icon: BookOpen },
  code: { label: "Code", Icon: GitFork },
};

const PRODUCT_NOTE = {
  off: "Switched off in Overview.",
  not_built: "Not in this build.",
  empty: "Nothing indexed yet.",
  nothing_found: "No match.",
  not_a_symbol: "Code searches exact symbol names (e.g. fetch_page).",
};

function handleRovingKey(e, values, current, onSelect, roleSelector) {
  let nextIdx = -1;
  const idx = Math.max(0, values.indexOf(current));
  if (e.key === "ArrowRight" || e.key === "ArrowDown") {
    nextIdx = (idx + 1) % values.length;
  } else if (e.key === "ArrowLeft" || e.key === "ArrowUp") {
    nextIdx = (idx - 1 + values.length) % values.length;
  } else if (e.key === "Home") {
    nextIdx = 0;
  } else if (e.key === "End") {
    nextIdx = values.length - 1;
  }
  if (nextIdx < 0) return;
  e.preventDefault();
  onSelect(values[nextIdx]);
  const container = e.currentTarget;
  requestAnimationFrame(() => {
    container.querySelectorAll(roleSelector)[nextIdx]?.focus();
  });
}

export default function Palette({ run = footnote } = {}) {
  const initial = useMemo(() => parsePaletteParams(location.search, location.hash), []);
  const [mode, setMode] = useState(initial.mode); // "search" | "capture"
  const [query, setQuery] = useState(initial.mode === "search" ? initial.query : "");
  const [captureText, setCaptureText] = useState(initial.mode === "capture" ? initial.query : "");
  const [filter, setFilter] = useState(initial.filter);
  const [active, setActive] = useState(0);
  const [searchState, setSearchState] = useState({ loading: false, data: null, error: null });
  const [projects, setProjects] = useState([]);
  const [scope, setScope] = useState("global");
  const [kind, setKind] = useState("fact");
  const [saving, setSaving] = useState(false);
  const [saved, setSaved] = useState(null);
  const [captureError, setCaptureError] = useState(null);
  const [notice, setNotice] = useState(null);

  const cardRef = useRef(null);
  const inputRef = useRef(null);
  const listRef = useRef(null);
  const seqRef = useRef(0);
  const noticeTimer = useRef(null);
  const listboxId = useId();
  const statusId = useId();

  const focusInput = useCallback(() => {
    inputRef.current?.focus();
    requestAnimationFrame(() => inputRef.current?.focus());
  }, []);

  const flash = useCallback((text, tone = "ok") => {
    setNotice({ text, tone });
    clearTimeout(noticeTimer.current);
    noticeTimer.current = setTimeout(() => setNotice(null), 3200);
  }, []);

  useEffect(() => () => clearTimeout(noticeTimer.current), []);

  // Immediate focus on open and whenever the window regains focus; signal first paint to Rust.
  useEffect(() => {
    focusInput();
    if (inApp) {
      const id = requestAnimationFrame(() => { reportReady().catch(() => {}); });
      return () => cancelAnimationFrame(id);
    }
  }, [focusInput]);

  useEffect(() => {
    const onFocus = () => {
      if (!cardRef.current?.contains(document.activeElement)) {
        focusInput();
      }
    };
    addEventListener("focus", onFocus);
    return () => removeEventListener("focus", onFocus);
  }, [focusInput]);

  // Lightweight project list for Capture scope chips (skips git status via `--quick`).
  useEffect(() => {
    let live = true;
    run("projects", "--quick")
      .then((res) => {
        if (!live) return;
        const names = (res?.projects ?? [])
          .filter((p) => p?.exists !== false && p?.name)
          .map((p) => p.name);
        setProjects(names);
      })
      .catch(() => {});
    return () => { live = false; };
  }, [run]);

  // Unified lookup across Memory, Library, and Code through `footnote find`.
  const runSearch = useCallback((raw) => {
    const q = raw.trim();
    const id = ++seqRef.current;
    if (!q) {
      setSearchState({ loading: false, data: null, error: null });
      return;
    }
    setSearchState((prev) => ({ ...prev, loading: true, error: null }));
    run("find", "--", q).then(
      (data) => {
        if (seqRef.current !== id) return;
        setSearchState({ loading: false, data, error: null });
      },
      (err) => {
        if (seqRef.current !== id) return;
        setSearchState({ loading: false, data: null, error: String(err) });
      },
    );
  }, [run]);

  const firstRunRef = useRef(true);
  useEffect(() => {
    if (mode !== "search") return;
    const trimmed = query.trim();
    if (!trimmed) {
      seqRef.current += 1;
      setSearchState({ loading: false, data: null, error: null });
      firstRunRef.current = false;
      return;
    }
    const delay = firstRunRef.current ? 0 : 140;
    firstRunRef.current = false;
    const t = setTimeout(() => runSearch(trimmed), delay);
    return () => clearTimeout(t);
  }, [mode, query, runSearch]);

  const trimmedQuery = query.trim();
  const findView = useMemo(
    () => (trimmedQuery && searchState.data ? flattenFindResults(searchState.data, filter) : null),
    [trimmedQuery, searchState.data, filter],
  );
  const starterActions = useMemo(
    () => (mode === "search" && !trimmedQuery ? filterQuickActions("") : []),
    [mode, trimmedQuery],
  );
  const items = useMemo(
    () => (mode !== "search" ? [] : trimmedQuery ? (findView?.items ?? []) : starterActions),
    [mode, trimmedQuery, findView, starterActions],
  );

  useEffect(() => {
    setActive(items.length > 0 ? 0 : -1);
  }, [items.length, filter, mode, trimmedQuery]);

  // Keep the active listbox option scrolled into view when navigating with arrow keys.
  useEffect(() => {
    if (active < 0 || !listRef.current) return;
    const activeItem = items[active];
    if (!activeItem) return;
    const el = listRef.current.querySelector(`[id="${CSS.escape(activeItem.domId)}"]`);
    el?.scrollIntoView?.({ block: "nearest" });
  }, [active, items]);

  const parsedCapture = useMemo(
    () => parseCaptureInput(captureText, { defaultScope: scope, defaultKind: kind, knownScopes: projects }),
    [captureText, scope, kind, projects],
  );

  const switchMode = useCallback((next, seed = null) => {
    setMode(next);
    setCaptureError(null);
    setSaved(null);
    if (next === "capture" && typeof seed === "string") {
      setCaptureText(seed);
    }
    focusInput();
  }, [focusInput]);

  const openInMain = useCallback((route) => {
    showMain(route).catch(() => {});
  }, []);

  const copyItem = useCallback(async (item) => {
    const text = formatResultCopy(item);
    if (!text) return;
    try {
      await navigator.clipboard?.writeText(text);
      const label = item.memoryId ? `Copied memory #${item.memoryId}` : `Copied ${item.product} match`;
      flash(`${label} · Esc to close`, "ok");
    } catch {
      flash("Clipboard unavailable · Shift+Enter opens Footnote", "warn");
    }
  }, [flash]);

  const activateItem = useCallback((item, openFull = false) => {
    if (!item) return;
    if (item.kind === "action") {
      if (item.action === "capture") {
        switchMode("capture", "");
      } else if (item.action === "route") {
        openInMain(item.route);
      }
      return;
    }
    if (openFull) {
      openInMain(item.route);
      return;
    }
    copyItem(item);
  }, [copyItem, openInMain, switchMode]);

  const submitCapture = useCallback(async () => {
    if (saving) return;
    if (!parsedCapture.valid) {
      setCaptureError(parsedCapture.error);
      focusInput();
      return;
    }
    setSaving(true);
    setCaptureError(null);
    setSaved(null);
    try {
      const res = await rememberMemory({
        text: parsedCapture.text,
        scope: parsedCapture.scope,
        kind: parsedCapture.kind,
        tags: parsedCapture.tags,
      });
      const first = res?.stored?.[0] ?? null;
      const dupes = Number(res?.duplicates ?? 0);
      setSaved({
        id: first?.id ?? null,
        scope: first?.scope ?? parsedCapture.scope,
        kind: first?.kind ?? parsedCapture.kind,
        text: first?.text ?? parsedCapture.text,
        duplicate: !first && dupes > 0,
      });
      setCaptureText("");
      flash(first?.id ? `Saved memory #${first.id} (${first.scope ?? parsedCapture.scope})` : "Memory already saved", "ok");
    } catch (err) {
      setCaptureError(String(err) === "ENGINE_MISSING" ? "The Footnote engine was not found." : String(err));
    } finally {
      setSaving(false);
      focusInput();
    }
  }, [saving, parsedCapture, focusInput, flash]);

  const onInputChange = (e) => {
    const val = e.target.value;
    if (mode === "search") {
      const prefix = detectCapturePrefix(val);
      if (prefix.matched) {
        switchMode("capture", prefix.rest);
        return;
      }
      setQuery(val);
    } else {
      setCaptureText(val);
      if (captureError) setCaptureError(null);
    }
  };

  // Global keyboard handling inside the palette (Esc always releases back to tray RAM).
  const onKeyDown = (e) => {
    if (e.key === "Escape") {
      e.preventDefault();
      closePalette().catch(() => {});
      return;
    }
    if (e.key === "Tab") {
      const card = cardRef.current;
      if (!card) return;
      const focusables = [...card.querySelectorAll(
        'button:not([disabled]), input:not([disabled]), [href], select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])',
      )].filter((el) => el.getAttribute("aria-hidden") !== "true" && el.tabIndex >= 0);
      if (focusables.length === 0) return;
      const first = focusables[0];
      const last = focusables[focusables.length - 1];
      const idx = focusables.indexOf(document.activeElement);
      if (e.shiftKey) {
        if (idx <= 0) {
          e.preventDefault();
          last.focus();
        }
      } else if (idx === -1 || idx >= focusables.length - 1) {
        e.preventDefault();
        first.focus();
      }
      return;
    }
    if ((e.ctrlKey || e.altKey) && !(e.ctrlKey && e.altKey) && (e.key === "1" || e.key === "2")) {
      e.preventDefault();
      switchMode(e.key === "1" ? "search" : "capture");
      return;
    }
    if (mode === "capture") {
      if (e.key === "Enter" && !e.shiftKey && e.target === inputRef.current) {
        e.preventDefault();
        submitCapture();
      } else if (e.key === "Backspace" && !captureText && document.activeElement === inputRef.current) {
        e.preventDefault();
        switchMode("search");
      }
      return;
    }
    const inInputOrList = e.target === inputRef.current || Boolean(e.target?.closest?.('[role="listbox"]'));
    if (!inInputOrList) return;
    if (e.key === "ArrowDown") {
      e.preventDefault();
      setActive((cur) => moveSelection(cur, 1, items.length));
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      setActive((cur) => moveSelection(cur, -1, items.length));
    } else if (e.key === "Home" && e.ctrlKey && items.length > 0) {
      e.preventDefault();
      setActive(0);
    } else if (e.key === "End" && e.ctrlKey && items.length > 0) {
      e.preventDefault();
      setActive(items.length - 1);
    } else if (e.key === "Enter") {
      e.preventDefault();
      if (trimmedQuery && !searchState.data && !searchState.loading && !searchState.error) {
        runSearch(trimmedQuery);
        return;
      }
      if (active >= 0 && items[active]) {
        activateItem(items[active], e.shiftKey);
      }
    }
  };

  const activeItem = active >= 0 ? items[active] : null;
  const hasListbox = mode === "search" && items.length > 0;
  const itemIndices = new Map(items.map((item, index) => [item, index]));
  const counts = findView?.counts ?? { all: 0, memory: 0, library: 0, code: 0 };

  return (
    <div className="pal-shell" onKeyDown={onKeyDown}>
      <div ref={cardRef} className="pal-card" role="dialog" aria-modal="true" aria-label="Footnote Quick Palette">
        <header className="pal-head">
          <span className={`pal-mode-ic${mode === "capture" ? " is-capture" : ""}`} aria-hidden="true">
            {mode === "capture" ? <Plus size={16} strokeWidth={2.1} /> : <SearchIcon size={16} strokeWidth={2} />}
          </span>
          <label htmlFor="pal-input" className="sr-only">
            {mode === "capture" ? "Capture a new memory" : "Search Memory, Library, and Code"}
          </label>
          <input
            id="pal-input"
            ref={inputRef}
            autoFocus
            className="pal-input"
            type="text"
            role="combobox"
            aria-autocomplete="list"
            aria-expanded={hasListbox}
            aria-controls={hasListbox ? listboxId : undefined}
            aria-activedescendant={hasListbox && activeItem ? activeItem.domId : undefined}
            aria-describedby={statusId}
            autoComplete="off"
            spellCheck={mode === "capture"}
            maxLength={mode === "capture" ? MAX_MEMORY_TEXT_LEN : MAX_QUERY_LEN}
            placeholder={
              mode === "capture"
                ? "Remember a fact, preference, or fix… (@project #tag)"
                : "Search Memory, Library, Code — or type > to capture"
            }
            value={mode === "capture" ? captureText : query}
            onChange={onInputChange}
          />
          <div
            className="pal-modes"
            role="tablist"
            aria-label="Palette mode"
            onKeyDown={(e) => handleRovingKey(e, ["search", "capture"], mode, (m) => switchMode(m), '[role="tab"]')}
          >
            <button
              type="button"
              role="tab"
              aria-selected={mode === "search"}
              tabIndex={mode === "search" ? 0 : -1}
              className="pal-mode-btn"
              onClick={() => switchMode("search")}
            >
              Search
            </button>
            <button
              type="button"
              role="tab"
              aria-selected={mode === "capture"}
              tabIndex={mode === "capture" ? 0 : -1}
              className="pal-mode-btn"
              onClick={() => switchMode("capture")}
            >
              Capture
            </button>
          </div>
          <button
            type="button"
            className="mw-btn close pal-close"
            onClick={() => closePalette().catch(() => {})}
            aria-label="Close palette"
            title="Close (Esc)"
          >
            <X size={14} strokeWidth={2} />
          </button>
        </header>

        {mode === "search" && trimmedQuery && (
          <div
            className="pal-filters"
            role="tablist"
            aria-label="Filter results by product"
            onKeyDown={(e) => handleRovingKey(e, SEARCH_FILTERS.map((f) => f.id), filter, setFilter, '[role="tab"]')}
          >
            {SEARCH_FILTERS.map((f) => (
              <button
                key={f.id}
                type="button"
                role="tab"
                aria-selected={filter === f.id}
                tabIndex={filter === f.id ? 0 : -1}
                className="pal-filter"
                onClick={() => setFilter(f.id)}
              >
                <span>{f.label}</span>
                {searchState.data && <span className="pal-cnt mono">{counts[f.id]}</span>}
              </button>
            ))}
          </div>
        )}

        <div className="pal-body" ref={listRef}>
          {mode === "capture" ? (
            <CapturePanel
              projects={projects}
              scope={scope}
              setScope={setScope}
              kind={kind}
              setKind={setKind}
              parsed={parsedCapture}
              saving={saving}
              saved={saved}
              error={captureError}
              onSave={submitCapture}
              onOpenMemory={() => openInMain("memory")}
            />
          ) : searchState.error ? (
            <div className="pal-state warn" role="alert">
              <CircleAlert size={16} strokeWidth={1.9} aria-hidden="true" />
              <div>
                <b>{searchState.error === "ENGINE_MISSING" ? "Footnote engine not found" : "Search failed"}</b>
                <p className="small">{searchState.error === "ENGINE_MISSING" ? "Install footnote or set FOOTNOTE_BIN to search." : searchState.error}</p>
              </div>
            </div>
          ) : searchState.loading ? (
            <div className="pal-loading" aria-busy="true" aria-label="Searching Memory, Library, and Code">
              <div className="pal-skel-row"><span className="skel w30" /><span className="skel w70" /></div>
              <div className="pal-skel-row"><span className="skel w20" /><span className="skel w70" /></div>
              <div className="pal-skel-row"><span className="skel w40" /><span className="skel w70" /></div>
            </div>
          ) : trimmedQuery && findView ? (
            findView.items.length > 0 ? (
              <div id={listboxId} role="listbox" aria-label="Unified search results" className="pal-list">
                {findView.sections
                  .filter((s) => s.items.length > 0)
                  .map((sec) => {
                    const meta = PRODUCT_META[sec.product] ?? { label: sec.product, Icon: SearchIcon };
                    return (
                      <div key={sec.product} className="pal-group" role="group" aria-label={meta.label}>
                        <div className="pal-group-title">
                          <span>{meta.label}</span>
                          <span className="mono">{sec.items.length}</span>
                        </div>
                        {sec.items.map((item) => {
                          const idx = itemIndices.get(item);
                          const isSelected = idx === active;
                          return (
                            <div
                              key={item.id}
                              className={`pal-row${isSelected ? " is-active" : ""}`}
                              onMouseEnter={() => setActive(idx)}
                            >
                              <span className={`pal-ic ${item.product}`} aria-hidden="true">
                                <meta.Icon size={14} strokeWidth={1.9} />
                              </span>
                              <div
                                id={item.domId}
                                role="option"
                                aria-selected={isSelected}
                                className="pal-row-main"
                                onClick={() => activateItem(item, false)}
                              >
                                <div className="pal-row-title">{item.title}</div>
                                <div className="pal-row-meta mono">
                                  {item.memoryId != null && <span className="pal-id">#{item.memoryId}</span>}
                                  <span>{item.detail}</span>
                                </div>
                                {item.snippet && <div className="pal-row-snip">{item.snippet}</div>}
                              </div>
                              <div className="pal-row-acts">
                                <button
                                  type="button"
                                  className="pal-act"
                                  tabIndex={isSelected ? 0 : -1}
                                  title="Copy (Enter)"
                                  aria-label={`Copy ${item.title}`}
                                  onClick={(e) => { e.stopPropagation(); copyItem(item); }}
                                >
                                  <Copy size={13} strokeWidth={1.9} />
                                </button>
                                <button
                                  type="button"
                                  className="pal-act"
                                  tabIndex={isSelected ? 0 : -1}
                                  title={`Open in ${meta.label} (Shift+Enter)`}
                                  aria-label={`Open ${meta.label}`}
                                  onClick={(e) => { e.stopPropagation(); openInMain(item.route); }}
                                >
                                  <ArrowUpRight size={14} strokeWidth={1.9} />
                                </button>
                              </div>
                            </div>
                          );
                        })}
                      </div>
                    );
                  })}
              </div>
            ) : (
              <div className="pal-empty">
                <p className="pal-empty-title">No matches for “{trimmedQuery}”</p>
                <div className="pal-notes">
                  {findView.sections.map((s) => (
                    <span key={s.product} className="pal-note-chip">
                      <b>{PRODUCT_META[s.product]?.label ?? s.product}:</b>{" "}
                      {s.state === "error" ? s.error : (PRODUCT_NOTE[s.state] ?? s.state)}
                    </span>
                  ))}
                </div>
                <button
                  type="button"
                  className="btn primary pal-capture-cta"
                  onClick={() => switchMode("capture", trimmedQuery)}
                >
                  <Plus size={14} strokeWidth={2} aria-hidden="true" />
                  Save “{trimmedQuery.length > 44 ? `${trimmedQuery.slice(0, 44)}…` : trimmedQuery}” as a memory
                </button>
              </div>
            )
          ) : (
            <div id={listboxId} role="listbox" aria-label="Quick actions" className="pal-list">
              <div className="pal-group" role="group" aria-label="Quick actions">
                <div className="pal-group-title">
                  <span>Quick actions</span>
                  <span className="mono">{starterActions.length}</span>
                </div>
                {starterActions.map((item, idx) => {
                  const isSelected = idx === active;
                  const ActionIcon =
                    item.action === "capture"
                      ? Sparkles
                      : item.route === "memory"
                        ? Brain
                        : item.route === "library"
                          ? BookOpen
                          : item.route === "code"
                            ? GitFork
                            : item.route === "inbox"
                              ? Inbox
                              : SearchIcon;
                  return (
                    <div
                      key={item.id}
                      id={item.domId}
                      role="option"
                      aria-selected={isSelected}
                      className={`pal-row${isSelected ? " is-active" : ""}`}
                      onMouseEnter={() => setActive(idx)}
                      onClick={() => activateItem(item, false)}
                    >
                      <span className={`pal-ic ${item.action === "capture" ? "capture" : (item.route ?? "search")}`} aria-hidden="true">
                        <ActionIcon size={14} strokeWidth={1.9} />
                      </span>
                      <div className="pal-row-main">
                        <div className="pal-row-title">{item.title}</div>
                        <div className="pal-row-meta">{item.detail}</div>
                      </div>
                      <span className="pal-row-hint mono">
                        {item.shortcut ? <kbd className="pal-kbd">{item.shortcut}</kbd> : <CornerDownLeft size={13} strokeWidth={1.8} aria-hidden="true" />}
                      </span>
                    </div>
                  );
                })}
              </div>
            </div>
          )}
        </div>

        <footer className="pal-foot">
          <div id={statusId} className="pal-status" role="status" aria-live="polite">
            {notice ? (
              <span className={`pal-notice${notice.tone === "warn" ? " warn" : ""}`}>
                {notice.tone === "warn" ? <CircleAlert size={13} strokeWidth={2} /> : <Check size={13} strokeWidth={2.2} />}
                <span>{notice.text}</span>
              </span>
            ) : (
              <span className="pal-hints">
                <span className="lens pal-lens" aria-hidden="true">1</span>
                {mode === "capture" ? (
                  <>
                    <span><kbd className="pal-kbd">Enter</kbd> Save</span>
                    <span><kbd className="pal-kbd">@scope</kbd> Project</span>
                    <span><kbd className="pal-kbd">#tag</kbd> Tag</span>
                    <span><kbd className="pal-kbd">Esc</kbd> Close</span>
                  </>
                ) : (
                  <>
                    <span><kbd className="pal-kbd">↑↓</kbd> Move</span>
                    <span><kbd className="pal-kbd">Enter</kbd> {trimmedQuery ? "Copy" : "Run"}</span>
                    {trimmedQuery && <span><kbd className="pal-kbd">⇧↵</kbd> Open</span>}
                    <span><kbd className="pal-kbd">&gt;</kbd> Capture</span>
                    <span><kbd className="pal-kbd">Esc</kbd> Close</span>
                  </>
                )}
              </span>
            )}
          </div>
          <span className="pal-shortcut mono" title="Global quick-palette shortcut (opt-in in Options)">
            {PALETTE_SHORTCUT_LABEL}
          </span>
        </footer>
      </div>
    </div>
  );
}

function CapturePanel({ projects, scope, setScope, kind, setKind, parsed, saving, saved, error, onSave, onOpenMemory }) {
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
