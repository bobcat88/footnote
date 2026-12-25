import "./projects.css";
import { useState } from "react";
import { Brain, Eye, GitCommitHorizontal, GitFork } from "lucide-react";
import AddProject from "./AddProject.jsx";
import { footnote, num } from "./data.js";
import IndexOffer from "./IndexOffer.jsx";
import ProjectCard from "./ProjectCard.jsx";
import { Tip, clip, toast } from "./ui.jsx";

export function Projects({ projects, refresh }) {
  const list = projects?.projects;
  const [offerRepos, setOfferRepos] = useState([]);
  const [error, setError] = useState(null);
  const openOffer = (repos) => {
    setError(null);
    setOfferRepos(repos);
  };
  const handleOfferDone = ({ succeeded, failed }) => {
    if (failed.length > 0) {
      setError(failed.map((f) => `${f.repo.root}: ${f.error}`).join("; "));
    }
    if (succeeded.length > 0) {
      refresh?.(["projects", "status"]);
    }
  };
  if (!list) return <div className="body"><span className="skel" /></div>;
  // A project whose folder is gone is noise: it is not shown (its memories stay; a new session there lists it again).
  const shown = list.filter((p) => p.exists);
  const todo = shown.filter((p) => !p.code_graph).map((p) => ({ name: p.name, root: p.path }));
  const graphs = shown.filter((p) => p.code_graph).length;
  const memories = shown.reduce((n, p) => n + (p.memories ?? 0), 0);
  const dirty = shown.filter((p) => p.git?.uncommitted > 0);
  return (
    <div className="body">
      <section className="hero lglass sq">
        <div>
          <div className="kicker">Projects</div>
          <div className="big">{num(shown.length)}</div>
          <div className="sub">Every folder where an agent started a session with Memory on.</div>
        </div>
        <div className="kpis">
          <div className="kpi"><span><Brain size={12} strokeWidth={1.9} aria-hidden="true" /> Memories</span><b>{num(memories)}</b></div>
          <div className="kpi"><span><GitFork size={12} strokeWidth={1.9} aria-hidden="true" /> Code graphs</span><b>{num(graphs)}<span className="dimmed small"> / {num(shown.length)}</span></b></div>
          <div className="kpi">
            <span><GitCommitHorizontal size={12} strokeWidth={1.9} aria-hidden="true" /> To commit</span>
            <b className={dirty.length ? "bad" : "ok"}>{dirty.length ? num(dirty.length) : "None"}</b>
          </div>
          <div className="hero-actions">
            {todo.length > 0 && (
              <button type="button" className="btn primary" disabled={offerRepos.length > 0}
                onClick={() => openOffer(todo)}>
                {`Index ${todo.length} without a graph`}
              </button>
            )}
            <AddProject refresh={refresh} />
          </div>
        </div>
      </section>
      {error && <p className="empty warn" role="alert">{error}</p>}
      {shown.length === 0 ? (
        <p className="empty">No project yet. A project appears here when an agent starts a session in it.</p>
      ) : (
        <div className="proj-grid">
          {shown.map((p) => <ProjectCard key={p.path} p={p} busy={null} onIndex={(path) => openOffer([{ name: p.name, root: path }])} refresh={refresh} />)}
        </div>
      )}
      <Ignored names={projects.ignored ?? []} refresh={refresh} />
      <IndexOffer repos={offerRepos} onClose={() => setOfferRepos([])} onDone={handleOfferDone} />
    </div>
  );
}

/** The projects the user ignored, each with a button that lists and records it again from its next session. */
function Ignored({ names, refresh }) {
  const [open, setOpen] = useState(false);
  if (names.length === 0) return null;
  const restore = (name) =>
    footnote("projects", "unignore", name).then(
      () => { toast(`${name} is listed again from its next session.`); refresh?.(["projects", "status"]); },
      (e) => toast(String(e), "warn"),
    );
  return (
    <section className="ignored">
      <button type="button" className="help-link small" aria-expanded={open} onClick={() => setOpen(!open)}>
        {names.length} ignored {names.length === 1 ? "project" : "projects"}
      </button>
      {open && (
        <div className="ignored-list">
          {names.map((n) => (
            <span key={n} className="chip ignored-chip">
              {clip(n, 32)}
              <Tip tip={`Stop ignoring ${n}`}>
                <button type="button" className="mw-btn" onClick={() => restore(n)} aria-label={`Stop ignoring ${n}`}>
                  <Eye size={13} strokeWidth={1.9} aria-hidden="true" />
                </button>
              </Tip>
            </span>
          ))}
        </div>
      )}
    </section>
  );
}
export default Projects;
