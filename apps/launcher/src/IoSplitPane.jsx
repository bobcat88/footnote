import { useId, useRef } from "react";
import { ArrowLeftRight, Database, ExternalLink, FileCode2, FileText, KeyRound, RefreshCw, Route, Search, Sparkles, X } from "lucide-react";
import { IO_ICONS } from "./CodeMap.jsx";
import { openOrCopySource } from "./code/openSource.js";
import { num } from "./data.js";
import { IO_CATEGORIES, IO_DIRECTIONS, directionLabel, nextCategoryId, nodeIdForEvidence } from "./ioMap.js";

export function IoSplitPane({
  project,
  ioState,
  filtered,
  category,
  setCategory,
  direction,
  setDirection,
  query,
  setQuery,
  searchId,
  activeScopeNode,
  ioScoped,
  setIoScoped,
  notice,
  focusedCite,
  onOpenCite,
  onCite,
  onRefresh,
  onClose,
}) {
  const tablistRef = useRef(null);
  const ioBaseId = useId();
  const ioTabPanelId = `${ioBaseId}-panel`;
  const ioTabId = (cat) => `${ioBaseId}-tab-${cat}`;
  const onCategoryKeyDown = (e) => {
    const next = nextCategoryId(category, e.key);
    if (!next) return;
    e.preventDefault();
    setCategory(next);
    requestAnimationFrame(() => {
      tablistRef.current?.querySelector(`[data-cat="${next}"]`)?.focus();
    });
  };
  const hasFilters = Boolean(query.trim()) || direction !== "all" || category !== "all";

  return (
    <div className="io-wrap">
      <div className="io-head">
        <div>
          <span className="eyebrow">On-demand I/O map</span>
          <h2>Inputs &amp; Outputs</h2>
        </div>
        <div className="io-head-actions">
          <button
            type="button"
            className="io-ic-btn"
            onClick={onRefresh}
            disabled={ioState.status === "loading"}
            aria-label="Refresh inputs and outputs"
            title="Refresh"
          >
            <RefreshCw size={13} strokeWidth={1.9} className={ioState.status === "loading" ? "spin" : ""} aria-hidden="true" />
          </button>
          <button
            type="button"
            className="io-ic-btn"
            onClick={onClose}
            aria-label="Close inputs and outputs split pane"
            title="Close split pane"
          >
            <X size={14} strokeWidth={1.9} aria-hidden="true" />
          </button>
        </div>
      </div>

      {activeScopeNode && (
        <div className="io-scope" role="group" aria-label="Scope">
          <button
            type="button"
            className={ioScoped ? "on" : ""}
            aria-pressed={ioScoped}
            onClick={() => setIoScoped(true)}
          >
            In <span className="mono">{activeScopeNode.title}</span>
          </button>
          <button
            type="button"
            className={!ioScoped ? "on" : ""}
            aria-pressed={!ioScoped}
            onClick={() => setIoScoped(false)}
          >
            All of {project}
          </button>
        </div>
      )}

      {ioState.status === "loading" ? (
        <div className="io-loading" role="status" aria-label="Scanning inputs and outputs">
          <span className="io-skel w60" />
          <span className="io-skel w90" />
          <span className="io-skel w75" />
          <span className="io-skel w85" />
          <span className="io-skel w50" />
        </div>
      ) : ioState.status === "error" ? (
        <div className="io-error" role="alert">
          <p>{ioState.error === "ENGINE_MISSING" ? "The Footnote engine was not found." : ioState.error}</p>
          <button type="button" className="primary" onClick={onRefresh}>Retry</button>
        </div>
      ) : (
        <>
          <div className="io-controls">
            <div className="io-search">
              <Search size={13} strokeWidth={1.9} aria-hidden="true" className="io-search-ic" />
              <label htmlFor={searchId} className="sr-only">Filter inputs and outputs</label>
              <input
                id={searchId}
                type="search"
                className="io-input mono"
                placeholder="Filter path, env, table, route…"
                value={query}
                onChange={(e) => setQuery(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Escape" && query) {
                    e.stopPropagation();
                    setQuery("");
                  }
                }}
                autoComplete="off"
                spellCheck="false"
              />
              {query && (
                <button type="button" className="io-clear" onClick={() => setQuery("")} aria-label="Clear filter">
                  <X size={12} strokeWidth={2} aria-hidden="true" />
                </button>
              )}
            </div>
            <div className="io-dirs" role="group" aria-label="Direction">
              {IO_DIRECTIONS.map((d) => (
                <button
                  key={d.id}
                  type="button"
                  className={direction === d.id ? "on" : ""}
                  aria-pressed={direction === d.id}
                  onClick={() => setDirection(d.id)}
                >
                  {d.label}
                </button>
              ))}
            </div>
          </div>

          <div
            ref={tablistRef}
            className="io-cats"
            role="tablist"
            aria-label="I/O categories"
            onKeyDown={onCategoryKeyDown}
          >
            <button
              type="button"
              role="tab"
              id={ioTabId("all")}
              data-cat="all"
              aria-selected={category === "all"}
              aria-controls={ioTabPanelId}
              tabIndex={category === "all" ? 0 : -1}
              className={`io-cat${category === "all" ? " on" : ""}`}
              onClick={() => setCategory("all")}
            >
              <span>All</span>
              <span className="io-cnt">{num(filtered.counts.total)}</span>
            </button>
            {IO_CATEGORIES.map((c) => {
              const Icon = IO_ICONS[c.id];
              const selected = category === c.id;
              return (
                <button
                  key={c.id}
                  type="button"
                  role="tab"
                  id={ioTabId(c.id)}
                  data-cat={c.id}
                  aria-selected={selected}
                  aria-controls={ioTabPanelId}
                  tabIndex={selected ? 0 : -1}
                  className={`io-cat${selected ? " on" : ""}`}
                  onClick={() => setCategory(c.id)}
                >
                  <Icon size={12} strokeWidth={1.9} aria-hidden="true" />
                  <span>{c.short}</span>
                  <span className="io-cnt">{num(filtered.counts[c.id])}</span>
                </button>
              );
            })}
          </div>

          <div className="io-meta">
            <span>
              {num(filtered.visibleTotal)} item{filtered.visibleTotal === 1 ? "" : "s"}
              {ioState.data?.files_scanned != null ? ` · ${num(ioState.data.files_scanned)} files scanned` : ""}
              {ioState.data?.truncated ? " · bounded" : ""}
            </span>
            {notice && <span className="io-notice mono">{notice}</span>}
            {focusedCite && onOpenCite && (
              <button
                type="button"
                className="io-cite mono"
                onClick={() => onOpenCite(focusedCite)}
                aria-label={`Open ${focusedCite.cite} in editor`}
              >
                Open in editor
              </button>
            )}
          </div>

          <div
            id={ioTabPanelId}
            role="tabpanel"
            aria-labelledby={ioTabId(category)}
            className={filtered.visibleTotal === 0 ? "io-empty" : "io-sections"}
          >
            {filtered.visibleTotal === 0 ? (
              filtered.unscopedTotal === 0 ? (
                <p className="hint">No static files, config, env vars, tables, or routes were detected in this repository.</p>
              ) : activeScopeNode && ioScoped ? (
                <>
                  <p className="hint">No matching inputs or outputs in <code>{activeScopeNode.title}</code>.</p>
                  <button type="button" className="io-reset" onClick={() => setIoScoped(false)}>
                    Show whole project ({num(filtered.unscopedTotal)})
                  </button>
                </>
              ) : (
                <>
                  <p className="hint">No entries match the current filter.</p>
                  {hasFilters && (
                    <button
                      type="button"
                      className="io-reset"
                      onClick={() => {
                        setCategory("all");
                        setDirection("all");
                        setQuery("");
                      }}
                    >
                      Clear filters
                    </button>
                  )}
                </>
              )
            ) : (
              filtered.sections.map((sec) => {
                if (category === "all" && sec.items.length === 0) return null;
                const Icon = IO_ICONS[sec.id];
                return (
                  <section key={sec.id} className="io-sec" aria-label={sec.label}>
                    <h3 className="io-sec-h">
                      <Icon size={12} strokeWidth={1.9} aria-hidden="true" />
                      <span>{sec.label}</span>
                      <span className="io-cnt">{num(sec.items.length)}</span>
                    </h3>
                    <ul className="io-list">
                      {sec.items.map((item) => (
                        <li key={`${sec.id}:${item.name}`} className="io-item">
                          <div className="io-item-top">
                            <span className="io-name mono" title={item.name}>{item.name}</span>
                            <span className={`io-dir d-${item.direction}`}>{directionLabel(item.direction)}</span>
                          </div>
                          {item.detail && <div className="io-detail">{item.detail}</div>}
                          {item.evidence?.length > 0 && (
                            <div className="io-cites">
                              {item.evidence.map((ev) => {
                                const cite = ev.cite || `${ev.path}:${ev.line}`;
                                return (
                                  <button
                                    key={`${cite}:${ev.direction}`}
                                    type="button"
                                    className="io-cite mono"
                                    onClick={() => onCite(ev)}
                                    aria-label={`Locate ${cite} on map and copy citation`}
                                    title={`Highlight on map & copy ${cite}`}
                                  >
                                    {cite}
                                  </button>
                                );
                              })}
                            </div>
                          )}
                        </li>
                      ))}
                    </ul>
                  </section>
                );
              })
            )}
          </div>
        </>
      )}
    </div>
  );
}

export default IoSplitPane;
