import { useState } from "react";
import { num, readDeadCode } from "./data.js";
import { StaleGraphNotice, useOnDemandRun } from "./Code.jsx";
import { Failed } from "./ui.jsx";

export function DeadCandidates({ root, exec }) {
  const [state, start] = useOnDemandRun();
  const run = () => start(() => readDeadCode(root, { exec }));
  const data = state.data;
  const programs = data?.programs ?? [];
  const unreferenced = data?.unreferenced_programs ?? [];
  const totalPrograms = data?.total_programs ?? programs.length;
  const totalLabels = data?.total_labels ?? 0;
  const totalDead = data?.total_dead_candidates ?? 0;
  const programsWithDead = programs.filter((p) => (p.dead_candidates?.length ?? 0) > 0);
  const isEmpty = data && totalPrograms === 0 && programs.length === 0 && unreferenced.length === 0;

  return (
    <div className="map">
      <div className="bar wrap">
        <button type="button" className="btn primary" disabled={state.loading} onClick={run}>
          {state.loading ? "Scanning…" : data ? "Rescan unused candidates" : "Scan unused candidates"}
        </button>
        {data && (
          <span className="dimmed">
            {num(totalPrograms)} programs · {num(totalLabels)} labels · {num(totalDead)} unreachable label candidates ·{" "}
            {num(unreferenced.length)} unreferenced in these sources
          </span>
        )}
      </div>

      {state.error ? (
        <Failed error={state.error} />
      ) : state.loading ? (
        <span className="skel" role="status" aria-label="Scanning unused candidates" />
      ) : !data ? (
        <p className="dimmed">
          Scans indexed programs for unreachable labels and programs with no callers in these sources. Results are
          static-analysis hypotheses, not guaranteed dead code. Runs only when you ask.
        </p>
      ) : (
        <>
          <StaleGraphNotice data={data} />
          <p className="dimmed">
            Programs marked <b>unreferenced in these sources</b> have no callers in the indexed files. This is a
            static-analysis hypothesis, not guaranteed dead code—external JCL, CICS tables, or dynamic callers may
            still invoke them.
          </p>
          {isEmpty ? (
            <p className="empty">No indexed COBOL programs found in this project.</p>
          ) : (
            <div className="split">
              <div className="map">
                <section aria-label="Unreachable label candidates">
                  <h3 className="section">Unreachable label candidates · {num(totalDead)}</h3>
                  {programsWithDead.length === 0 ? (
                    <p className="dimmed">No unreachable paragraphs or sections found in the indexed programs.</p>
                  ) : (
                    programsWithDead.map((p) => (
                      <div key={`${p.program}:${p.path}:${p.line}`} className="panel">
                        <div className="bar wrap">
                          <b className="mono">{p.program}</b>
                          <span className="mono dimmed">{p.path}:{p.line}</span>
                          <span className="dimmed">
                            {p.status_label || (p.callers_count === 0 ? "unreferenced in these sources" : "referenced")}
                          </span>
                        </div>
                        <ul className="plain">
                          {p.dead_candidates.map((d) => (
                            <li key={`${d.name}:${d.line}`}>
                              <span className="mono">{d.name}</span>
                              <span className="mono dimmed">
                                {d.is_section ? "section" : "paragraph"} · {d.line}–{d.end_line}
                              </span>
                            </li>
                          ))}
                        </ul>
                      </div>
                    ))
                  )}
                </section>
              </div>

              <aside className="panel">
                <h2 className="title">Unreferenced in these sources</h2>
                <p className="dimmed">Hypotheses only (zero callers found in indexed workspace).</p>
                {unreferenced.length === 0 ? (
                  <p className="dimmed">None.</p>
                ) : (
                  <ul className="plain">
                    {unreferenced.map((name) => (
                      <li key={name}>
                        <span className="mono">{name}</span>
                        <span className="dimmed">unreferenced in these sources</span>
                      </li>
                    ))}
                  </ul>
                )}
              </aside>
            </div>
          )}
        </>
      )}
    </div>
  );
}

export default DeadCandidates;
