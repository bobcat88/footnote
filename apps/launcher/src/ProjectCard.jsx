import "./projects.css";
import { useEffect, useState } from "react";
import { Brain, Check, CheckCheck, CircleAlert, EyeOff, GitCommitHorizontal, GitFork, Loader2, ScanSearch, Send } from "lucide-react";
import { footnote, num, openProjectFolder, seen, shortDate } from "./data.js";
import { sessionName, takenLine, waitingTip } from "./asks.js";
import { PathPill, Tip, clip, toast } from "./ui.jsx";

const NAME_MAX = 24;

/** Commits running now, by project: a run outlives the card that started it (another screen, a refresh). */
const running = new Set();
const announce = () => dispatchEvent(new Event("footnote-commit-run"));

/** One project as a glass card: name, folder (drive squircle + last folder, opens the folder), then pictograms for its
 * memories, code graph and uncommitted changes. Each pictogram explains itself on hover. The commit pictogram sends the
 * engine's commit-and-push request to the project's last agent session (`footnote agent-ask`); while it waits, a click
 * withdraws it, and once taken its tip says which session took it and when. */
export default function ProjectCard({ p, busy, onIndex, refresh, exec = footnote }) {
  const [asking, setAsking] = useState(false);
  const [ignoring, setIgnoring] = useState(false);
  const ignore = async () => {
    setIgnoring(true);
    try {
      await exec("projects", "ignore", p.name);
      await refresh?.(["projects", "status"]);
      toast(`Ignoring ${p.name}: it leaves the list and new sessions there are not recorded.`, "ok", {
        action: { label: "Undo", run: () => exec("projects", "unignore", p.name).then(() => refresh?.(["projects", "status"]), (e) => toast(String(e), "warn")) },
      });
    } catch (e) {
      toast(String(e), "warn");
      setIgnoring(false);
    }
  };
  const open = () => openProjectFolder(p.path).catch((e) => toast(String(e), "warn"));
  const waiting = p.ask?.kind === "commit";
  const taken = waiting ? null : takenLine(p.ask_taken);
  const [, rerender] = useState(0);
  useEffect(() => {
    const on = () => rerender((n) => n + 1);
    addEventListener("footnote-commit-run", on);
    return () => removeEventListener("footnote-commit-run", on);
  }, []);
  const committing = running.has(p.name);
  // A click commits and pushes now: the agent last used here runs unattended (`footnote agent-commit`). With no agent
  // command line installed, the request waits for the next agent turn instead (`agent-ask`); a click withdraws that.
  const ask = async () => {
    if (waiting) {
      setAsking(true);
      try {
        await exec("agent-ask", p.name, "--cancel");
        toast(`Withdrew the commit request for ${p.name}.`);
        await refresh?.(["projects"]);
      } catch (e) {
        toast(String(e), "warn");
      } finally {
        setAsking(false);
      }
      return;
    }
    running.add(p.name);
    announce();
    try {
      const r = await exec("agent-commit", p.name);
      const left = r?.uncommitted ?? 0;
      toast(`${p.name}: ${clip(r?.said || "done", 220)}${left ? ` (${left} left uncommitted)` : ""}`, left ? "warn" : "ok", { sticky: true });
    } catch (e) {
      if (/is installed on PATH/.test(String(e))) {
        try {
          const q = await exec("agent-ask", p.name);
          const who = sessionName(q?.agent, q?.session);
          toast(who
            ? `No agent command line found: sent to ${who}. It commits and pushes at its next turn; while idle it cannot be reached.`
            : `No agent command line found: ${p.name}'s next agent turn commits and pushes instead.`);
        } catch (askErr) {
          toast(`${p.name}: ${clip(String(askErr), 200)}`, "warn", { sticky: true });
        }
      } else {
        toast(`${p.name}: ${clip(String(e), 200)}`, "warn", { sticky: true });
      }
    } finally {
      running.delete(p.name);
      announce();
      refresh?.(["projects"]);
    }
  };
  const name = clip(p.name, NAME_MAX);
  const dirty = p.git?.uncommitted ?? 0;
  return (
    <article className={`proj surface sq lit${p.exists ? "" : " gone"}`}>
      <div className="proj-head">
        <Tip tip={name !== p.name ? p.name : null}><h3 className="proj-name">{name}</h3></Tip>
        <Tip tip={`First seen ${shortDate(p.first_seen)} · last seen ${seen(p.last_seen)}`}>
          <span className="proj-when" tabIndex={0}>{seen(p.last_seen)}</span>
        </Tip>
      </div>
      <PathPill path={p.path} onOpen={p.exists ? open : undefined} missing={!p.exists} />
      <div className="stats">
        <Tip tip={`${num(p.memories)} ${p.memories === 1 ? "memory" : "memories"} saved in this project`}>
          <span className={`stat${p.memories > 0 ? " on" : ""}`} tabIndex={0} role="img" aria-label={`${num(p.memories)} memories`}>
            <span className="stat-ic"><Brain size={13} strokeWidth={1.9} /></span>{num(p.memories)}
          </span>
        </Tip>
        {p.code_graph ? (
          <Tip tip="Code graph built: agents can ask who calls what">
            <span className="stat idle on" tabIndex={0} role="img" aria-label="Code graph built">
              <span className="stat-ic"><GitFork size={13} strokeWidth={1.9} /></span>
            </span>
          </Tip>
        ) : p.exists && onIndex ? (
          <Tip tip={busy ? "Building the code graph…" : "Build the code graph. A parser reads the source; no project code runs."}>
            <button type="button" className="stat idle" disabled={busy !== null && busy !== undefined} onClick={() => onIndex(p.path)}
              aria-label={`Build the code graph of ${p.name}`}>
              <span className="stat-ic">
                {busy === p.path ? <GraphBuild size={13} /> : <ScanSearch size={13} strokeWidth={1.9} />}
              </span>
            </button>
          </Tip>
        ) : null}
        {p.git && (dirty > 0 && waiting ? (
          <Tip tip={waitingTip(p.name, p.ask)}>
            <button type="button" className="stat sent" onClick={ask} disabled={asking}
              aria-label={`Commit request waiting for ${sessionName(p.ask?.agent, p.ask?.session) ?? "the agent"} in ${p.name}: withdraw it`}>
              <span className="stat-ic"><Send size={12} strokeWidth={2.2} /></span>{num(dirty)}
            </button>
          </Tip>
        ) : dirty > 0 && committing ? (
          <Tip tip={`The agent is committing and pushing ${p.name}…`}>
            <span className="stat sent" role="status" aria-label={`Committing and pushing ${p.name}`} tabIndex={0}>
              <span className="stat-ic"><Loader2 size={12} strokeWidth={2.2} className="spin" /></span>{num(dirty)}
            </span>
          </Tip>
        ) : dirty > 0 && taken ? (
          <Tip tip={`${taken} ${num(dirty)} change${dirty === 1 ? "" : "s"} still uncommitted. Click: the agent last used here commits and pushes now, in the background.`}>
            <button type="button" className="stat sent" onClick={ask} disabled={asking}
              aria-label={`${taken} ${num(dirty)} uncommitted changes in ${p.name}: commit and push now`}>
              <span className="stat-ic"><CheckCheck size={13} strokeWidth={2.2} /></span>{num(dirty)}
            </button>
          </Tip>
        ) : dirty > 0 ? (
          <Tip tip={`${num(dirty)} uncommitted change${dirty === 1 ? "" : "s"}. Click: the agent last used here commits and pushes now, in the background.`}>
            <button type="button" className="stat bad" onClick={ask} disabled={asking}
              aria-label={`${num(dirty)} uncommitted changes in ${p.name}: commit and push now`}>
              <span className="stat-ic"><GitCommitHorizontal size={13} strokeWidth={2.2} /></span>{num(dirty)}
            </button>
          </Tip>
        ) : (
          <Tip tip={taken ? `Everything is committed. ${taken}` : "Everything is committed"}>
            <span className="stat idle on" tabIndex={0} role="img" aria-label={taken ? `Everything is committed. ${taken}` : "Everything is committed"}>
              <span className="stat-ic"><Check size={13} strokeWidth={2.2} /></span>
            </span>
          </Tip>
        ))}
        {!p.exists && (
          <Tip tip="This folder no longer exists">
            <span className="stat warn idle" tabIndex={0} role="img" aria-label="Folder missing">
              <span className="stat-ic"><CircleAlert size={13} strokeWidth={1.9} /></span>
            </span>
          </Tip>
        )}
        <span className="stats-end">
          <Tip tip="Ignore: stop listing this project and recording new sessions in it. Its memories stay.">
            <button type="button" className="stat idle ignore" onClick={ignore} disabled={ignoring} aria-label={`Ignore ${p.name}`}>
              <span className="stat-ic"><EyeOff size={13} strokeWidth={1.9} /></span>
            </button>
          </Tip>
        </span>
      </div>
    </article>
  );
}

// Indexing builds a call graph, so the busy mark draws one: edges trace in turn and light the node they reach.
function GraphBuild({ size = 14 }) {
  const edges = [[3, 3, 11, 4], [3, 3, 4, 11], [11, 4, 11, 11], [4, 11, 11, 11]];
  const nodes = [[3, 3], [11, 4], [4, 11], [11, 11]];
  return (
    <svg className="graph-build" width={size} height={size} viewBox="0 0 14 14" aria-hidden="true">
      {edges.map(([x1, y1, x2, y2], i) => (
        <line key={i} x1={x1} y1={y1} x2={x2} y2={y2} pathLength="1" style={{ animationDelay: `${i * 0.35}s` }} />
      ))}
      {nodes.map(([cx, cy], i) => <circle key={i} cx={cx} cy={cy} r="1.7" style={{ animationDelay: `${i * 0.35}s` }} />)}
    </svg>
  );
}
