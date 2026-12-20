import { useState } from "react";
import { DEFAULT_DIFF_IMPACT_DEPTH, num, readDiffImpact } from "./data.js";
import { DEPTH_OPTIONS, StaleGraphNotice, useOnDemandRun } from "./Code.jsx";
import { Failed, Select } from "./ui.jsx";

export function DiffImpact({ root, projectName, exec, onInspectSymbol }) {
  const [depth, setDepth] = useState(DEFAULT_DIFF_IMPACT_DEPTH);
  const [state, start] = useOnDemandRun();
  const run = () => start(() => readDiffImpact(root, { depth, exec }));
  const data = state.data;
  const changedFiles = data?.changed_files ?? [];
  const changedSymbols = data?.changed_symbols ?? [];
  const callers = data?.callers ?? [];
  const tests = data?.tests ?? [];
  const files = data?.files ?? [];
  const blocks = data?.blocks ?? [];
  const untracked = data?.untracked_files ?? [];
  const counts = data?.counts ?? {};
  const totalCallers = counts.callers ?? callers.length;
  const totalTests = counts.tests ?? tests.length;
  const truncated = totalCallers > callers.length || totalTests > tests.length;
  const isEmptyDiff =
    data &&
    changedFiles.length === 0 &&
    changedSymbols.length === 0 &&
    files.length === 0 &&
    callers.length === 0 &&
    tests.length === 0 &&
    untracked.length === 0;

  return (
    <div className="map">
      <div className="bar wrap">
        <Select value={depth} options={DEPTH_OPTIONS} onChange={setDepth} label="Traversal depth" />
        <button type="button" className="btn primary" disabled={state.loading} onClick={run}>
          {state.loading ? "Analyzing…" : data ? "Refresh diff impact" : "Analyze current changes"}
        </button>
        {data && (
          <span className="dimmed">
            Traversal limit: {num(data.depth ?? depth)} {Number(data.depth ?? depth) === 1 ? "hop" : "hops"}
            {data.origin ? ` · ${data.origin} graph` : ""}
          </span>
        )}
      </div>

      {state.error ? (
        <Failed error={state.error} />
      ) : state.loading ? (
        <span className="skel" role="status" aria-label="Analyzing current changes" />
      ) : !data ? (
        <p className="dimmed">
          Inspects pending working-tree <code>git diff</code> changes against <code>HEAD</code> without typing a symbol
          name. Runs only when you ask.
        </p>
      ) : (
        <>
          <StaleGraphNotice data={data} />
          {truncated && (
            <p className="warn" role="status">
              Truncated to engine limit: showing {num(callers.length)} of {num(totalCallers)} callers and{" "}
              {num(tests.length)} of {num(totalTests)} tests.
            </p>
          )}
          {isEmptyDiff ? (
            <p className="empty">No pending working-tree changes against <code>HEAD</code>.</p>
          ) : (
            <div className="split">
              <div className="map">
                <section aria-label="Changed symbols">
                  <h3 className="section">Changed symbols · {num(changedSymbols.length)}</h3>
                  {changedSymbols.length === 0 ? (
                    <p className="dimmed">No indexed symbols inside the changed hunks.</p>
                  ) : (
                    <ul className="plain">
                      {changedSymbols.map((s) => (
                        <li key={`${s.path}:${s.name}:${s.lines?.[0] ?? 0}`}>
                          <button
                            type="button"
                            className="place-btn"
                            onClick={() =>
                              onInspectSymbol?.({
                                project: projectName,
                                root,
                                file: s.path,
                                line: s.lines?.[0] ?? 1,
                                symbol: s.name,
                              })
                            }
                            aria-label={`Inspect ${s.name} at ${s.path}:${s.lines?.[0] ?? 1}`}
                          >
                            <span className="mono">{s.name}</span>
                            <span className="mono dimmed">
                              {s.kind} · {s.path}
                              {s.lines?.length >= 2 ? `:${s.lines[0]}–${s.lines[1]}` : ""}
                            </span>
                          </button>
                        </li>
                      ))}
                    </ul>
                  )}
                </section>

                <section aria-label="Impacted callers">
                  <h3 className="section">Impacted callers · {num(totalCallers)}</h3>
                  {callers.length === 0 ? (
                    <p className="dimmed">No external callers reached within {num(data.depth ?? depth)} hops.</p>
                  ) : (
                    <ul className="plain impact">
                      {callers.map((c) => (
                        <li key={`${c.path}:${c.name}:${c.line}:${c.level}`}>
                          <button
                            type="button"
                            className="place-btn"
                            onClick={() =>
                              onInspectSymbol?.({
                                project: projectName,
                                root,
                                file: c.path,
                                line: c.line ?? 1,
                                symbol: c.name,
                              })
                            }
                            aria-label={`Inspect caller ${c.name} at ${c.path}:${c.line}`}
                          >
                            <span>
                              <span className="lvl">L{c.level}</span>{" "}
                              <span className="mono">{c.name}</span>
                            </span>
                            <span className="mono dimmed">{c.path}:{c.line}</span>
                          </button>
                        </li>
                      ))}
                    </ul>
                  )}
                </section>

                <section aria-label="Impacted tests">
                  <h3 className="section">Impacted tests · {num(totalTests)}</h3>
                  {tests.length === 0 ? (
                    <p className="dimmed">No tests reached within {num(data.depth ?? depth)} hops.</p>
                  ) : (
                    <ul className="plain impact">
                      {tests.map((t) => (
                        <li key={`${t.path}:${t.name}:${t.line}:${t.level}`}>
                          <button
                            type="button"
                            className="place-btn"
                            onClick={() =>
                              onInspectSymbol?.({
                                project: projectName,
                                root,
                                file: t.path,
                                line: t.line ?? 1,
                                symbol: t.name,
                              })
                            }
                            aria-label={`Inspect test ${t.name} at ${t.path}:${t.line}`}
                          >
                            <span>
                              <span className="lvl">L{t.level}</span>{" "}
                              <span className="mono">{t.name}</span>
                            </span>
                            <span className="mono dimmed">{t.path}:{t.line}</span>
                          </button>
                        </li>
                      ))}
                    </ul>
                  )}
                </section>
              </div>

              <aside className="panel">
                <h2 className="title">Impact summary</h2>
                <p className="dimmed">
                  {num(counts.changed_files ?? changedFiles.length)} changed · {num(counts.files ?? files.length)} impacted files ·{" "}
                  {num(totalCallers)} callers · {num(totalTests)} tests
                </p>
                <h3 className="section">Impacted files · {num(files.length)}</h3>
                {files.length === 0 ? (
                  <p className="dimmed">None.</p>
                ) : (
                  <ul className="plain">
                    {files.map((f) => (
                      <li key={f}><span className="mono">{f}</span></li>
                    ))}
                  </ul>
                )}
                {changedFiles.length > 0 && (
                  <>
                    <h3 className="section">Changed files · {num(changedFiles.length)}</h3>
                    <ul className="plain">
                      {changedFiles.map((f) => (
                        <li key={f.path ?? f}><span className="mono">{f.path ?? f}</span></li>
                      ))}
                    </ul>
                  </>
                )}
                {blocks.length > 0 && (
                  <>
                    <h3 className="section">Impacted blocks · {num(blocks.length)}</h3>
                    <ul className="plain">
                      {blocks.map((b) => (
                        <li key={b}><span className="mono">{b}</span></li>
                      ))}
                    </ul>
                  </>
                )}
                {untracked.length > 0 && (
                  <>
                    <h3 className="section">Untracked files · {num(untracked.length)}</h3>
                    <ul className="plain">
                      {untracked.map((u) => (
                        <li key={u}><span className="mono">{u}</span></li>
                      ))}
                    </ul>
                  </>
                )}
              </aside>
            </div>
          )}
        </>
      )}
    </div>
  );
}

/** On-demand dead-code candidates and unreferenced-program hypotheses (`code-dead`, #652). */
export default DiffImpact;
