import "./activity.css";
import { useState } from "react";
import { Brain, MessageSquareText, PlayCircle, Send, Sparkle } from "lucide-react";
import { num, seen, shortDate } from "./data.js";
import { KindIcon } from "./Memory.jsx";
import { Failed, Scroll, Tabs, Tip, clip, useRead } from "./ui.jsx";


const PERIODS = [[7, "7 days"], [30, "30 days"], [90, "90 days"]];
const utcDay = (t) => new Date(t).toISOString().slice(0, 10);
const active = (d) => d.saved || d.prompts_given_memories || d.sessions;

const WEEKDAYS = ["M", "T", "W", "T", "F", "S", "S"];
const utc = (iso) => new Date(`${iso}T00:00:00Z`);

/** The period as a calendar, Monday first: each day shows its date and the memories saved that day, tinted by how many.
 *  Days with no activity cannot be picked. */
function DayCalendar({ days, day, pick }) {
  if (days.length === 0) return null;
  const byDate = new Map(days.map((d) => [d.date, d]));
  const first = utc(days[0].date), last = utc(days[days.length - 1].date);
  const start = new Date(first);
  start.setUTCDate(start.getUTCDate() - ((start.getUTCDay() + 6) % 7));
  const cells = [];
  for (const t = new Date(start); t <= last || cells.length % 7; t.setUTCDate(t.getUTCDate() + 1)) cells.push(new Date(t));
  const peak = Math.max(1, ...days.map((d) => d.saved ?? 0));
  const today = new Date().toISOString().slice(0, 10);
  const month = (t) => t.toLocaleDateString(undefined, { month: "short", timeZone: "UTC" });
  const range = month(first) === month(last) ? `${month(first)} ${first.getUTCFullYear()}` : `${month(first)} – ${month(last)} ${last.getUTCFullYear()}`;
  return (
    <section className="cal surface sq" aria-label="Active days">
      <div className="cal-head"><b>{range}</b><span>memories saved</span></div>
      <div className="cal-grid" role="group" aria-label="Pick a day">
        {WEEKDAYS.map((w, i) => <span key={i} className="wd" aria-hidden="true">{w}</span>)}
        {cells.map((t) => {
          const iso = t.toISOString().slice(0, 10), d = byDate.get(iso);
          if (!d) return <span key={iso} className="cell out" aria-hidden="true" />;
          const on = active(d), n = d.saved ?? 0;
          return (
            <Tip key={iso} tip={`${shortDate(iso)} · ${num(d.prompts_given_memories)} recalls · ${num(n)} saved`}>
              <button type="button" className={`cell${iso === today ? " today" : ""}`} disabled={!on} aria-pressed={iso === day}
                onClick={() => pick(iso)} style={{ "--heat": n ? 0.12 + (0.5 * n) / peak : 0 }}
                aria-label={`${seen(iso)}: ${num(n)} saved, ${num(d.prompts_given_memories)} recalls`}>
                <span className="dn">{t.getUTCDate() === 1 ? `${t.getUTCDate()} ${month(t)}` : t.getUTCDate()}</span>
                <b>{on ? num(n) : ""}</b>
              </button>
            </Tip>
          );
        })}
      </div>
    </section>
  );
}

export function Activity() {
  const [days, setDays] = useState(30);
  const { data, error } = useRead(["activity", "--days", String(days)]);
  const [picked, setPicked] = useState(null);
  const all = data?.days ?? [];
  const live = all.filter(active).slice().reverse();
  const day = picked && live.some((d) => d.date === picked) ? picked : live[0]?.date ?? null;
  const sum = (k) => all.reduce((n, d) => n + (d[k] ?? 0), 0);
  const peak = Math.max(1, ...all.map((d) => d.prompts_given_memories));
  const recalls = (data?.recent ?? []).filter((r) => utcDay(r.t) === day);
  const chosen = live.find((d) => d.date === day);
  return (
    <div className="body">
      <div className="toolbar">
        <Tabs value={days} options={PERIODS} onChange={setDays} label="Period" />
        {data?.note && <span className="count">{data.note}</span>}
      </div>
      {error ? <Failed error={error} /> : !data ? <span className="skel big" /> : (
        <>
          <section className="hero lglass sq">
            <div>
              <div className="kicker">Recalls · {days} days</div>
              <div className="big">{num(sum("prompts_given_memories"))}</div>
              <div className="sub">
                {num(sum("saved"))} memories saved · {num(sum("sessions"))} sessions · {num(live.length)} active {live.length === 1 ? "day" : "days"}
              </div>
            </div>
            <div className="bars-wrap" style={{ "--bars": all.length }}>
              <div className="bars" role="group" aria-label="Recalls per day; pick a day to see what happened">
                {all.map((d) => (
                  <Tip key={d.date} tip={`${shortDate(d.date)} · ${num(d.prompts_given_memories)} recalls · ${num(d.saved)} saved`}>
                    <button type="button" aria-pressed={d.date === day} disabled={!active(d)} onClick={() => setPicked(d.date)}
                      aria-label={`${shortDate(d.date)}: ${num(d.prompts_given_memories)} recalls`} style={{ height: "100%", flex: 1 }}>
                      <span style={{ height: `${Math.max(2, (100 * d.prompts_given_memories) / peak)}%` }} />
                    </button>
                  </Tip>
                ))}
              </div>
              {all.length > 0 && (
                <div className="bars-axis"><span>{shortDate(all[0].date)}</span><span>{shortDate(all[all.length - 1].date)}</span></div>
              )}
            </div>
          </section>

          {live.length === 0 ? (
            <p className="empty">Nothing happened in this period. Memory logs a day once an agent saves or recalls.</p>
          ) : (
            <div className="act-split">
              <DayCalendar days={all} day={day} pick={setPicked} />
              <section className="tbl-card day-log surface sq" aria-labelledby="day-title">
                <h2 id="day-title">
                  {day && shortDate(day)}
                  {chosen && (
                    <span className="note">{num(chosen.prompts_given_memories)} recalls · {num(chosen.saved)} saved · {num(chosen.sessions)} sessions</span>
                  )}
                </h2>
                {recalls.length === 0 ? (
                  <p className="empty">The recall log keeps the latest recalls only; none of them is from this day.</p>
                ) : (
                  <Scroll label={`Recalls of ${day && shortDate(day)}`}>
                  <table className="gtbl">
                    <colgroup><col style={{ width: 92 }} /><col style={{ width: 140 }} /><col style={{ width: 170 }} /><col /></colgroup>
                    <thead><tr><th scope="col">Time</th><th scope="col">Event</th><th scope="col">Project</th><th scope="col">Memories given</th></tr></thead>
                    <tbody>
                      {recalls.map((r) => (
                        <tr key={`${r.t}-${r.event}`}>
                          <td className="mono">{new Date(r.t).toLocaleTimeString(undefined, { hour: "2-digit", minute: "2-digit" })}</td>
                          <td>
                            <span className="ev-ic">
                              {r.event === "pack" ? <PlayCircle size={13} strokeWidth={1.9} aria-hidden="true" /> : <MessageSquareText size={13} strokeWidth={1.9} aria-hidden="true" />}
                              {r.event === "pack" ? "Session start" : "Prompt"}
                            </span>
                          </td>
                          <td><Tip tip={r.project && r.project.length > 20 ? r.project : null}><span className="t">{clip(r.project ?? "–", 20)}</span></Tip></td>
                          <td>
                            <div className="mem-refs">
                              {r.memories.map((m) => (
                                <div key={m.id} className="mem-ref">
                                  <span className="mono id">#{m.id}</span>
                                  {m.gone ? <span /> : <KindIcon kind={m.kind} small />}
                                  {m.gone ? <span className="dimmed">no longer in memory</span> : (
                                    <Tip tip={<>{m.text}<br /><span className="dimmed">{m.kind} · {m.scope} · {m.observed_at}</span></>}>
                                      <span className="t">{clip(m.text, 110)}</span>
                                    </Tip>
                                  )}
                                </div>
                              ))}
                            </div>
                          </td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                  </Scroll>
                )}
              </section>
            </div>
          )}

          {data.most_used?.length > 0 && (
            <section className="tbl-card surface sq" aria-labelledby="most-title">
              <h2 id="most-title"><Sparkle size={14} strokeWidth={1.9} className="ok" aria-hidden="true" /> Most recalled</h2>
              <table className="gtbl">
                <colgroup><col style={{ width: 64 }} /><col style={{ width: 40 }} /><col /><col style={{ width: 160 }} /><col style={{ width: 80 }} /></colgroup>
                <thead><tr><th scope="col">#</th><th scope="col"><span className="sr-only">Kind</span></th><th scope="col">Memory</th><th scope="col">Scope</th><th scope="col" className="num">Times</th></tr></thead>
                <tbody>
                  {data.most_used.map((m) => (
                    <tr key={m.id}>
                      <td className="mono id">#{m.id}</td>
                      <td>{m.memory && <KindIcon kind={m.memory.kind} small />}</td>
                      <td>
                        {m.memory ? (
                          <Tip tip={m.memory.text.length > 120 ? m.memory.text : null}><span className="t">{clip(m.memory.text, 120)}</span></Tip>
                        ) : <span className="dimmed">no longer in memory</span>}
                      </td>
                      <td>{m.memory ? clip(m.memory.scope, 22) : "–"}</td>
                      <td className="num mono">{num(m.times)}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </section>
          )}
        </>
      )}
    </div>
  );
}

export default Activity;
