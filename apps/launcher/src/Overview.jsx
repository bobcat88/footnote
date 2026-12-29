import "./overview.css";
import { useEffect, useState } from "react";
import { Brain, Check, CircleAlert, Copy, FolderGit2, GitCommitHorizontal, GitFork, Plug, RefreshCw, Webhook, Wrench } from "lucide-react";
import ActivityWeek from "./ActivityWeek.jsx";
import { AGENTS, footnote, mb, num, openCodex, openSupport, shortDate, switchTo } from "./data.js";
import { Switch, Tip, clip, toast } from "./ui.jsx";
import ProjectCard from "./ProjectCard.jsx";

export function useUpdatedNote(status) {
  const version = status?.version;
  useEffect(() => {
    if (!version) return;
    let seen = null;
    try {
      seen = localStorage.getItem("footnote.version.seen");
      localStorage.setItem("footnote.version.seen", version);
    } catch {
      return; // no storage: no way to tell a new version from a first start
    }
    if (!seen || seen === version) return;
    const agents = (status.products?.memory?.agents ?? []).filter((a) => a.mcp_server).map((a) => AGENTS[a.agent] ?? a.agent);
    toast(
      `Updated to ${version}. Restart ${agents.length ? agents.join(", ") : "your agents"} to load the new MCP server; hooks use it already.`,
      "ok",
      { sticky: true },
    );
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [version]);
}

export function Overview({ status, projects, activity, refresh, go }) {
  const p = status?.products;
  const memory = p?.memory;
  const code = p?.code;
  const sw = (key, title) => ({ product: key, title, built: p?.[key]?.built, enabled: p?.[key]?.enabled !== false, refresh });
  const projectList = Array.isArray(projects?.projects) ? projects.projects : [];
  const recent = projectList.filter((x) => x.exists).slice(0, 6);
  return (
    <div className="body overview-grid">
      <div className="overview-main">
        <div className="row">
          <Card {...sw("memory", "Memory")} big={memory && (memory.built === false ? "–" : num(memory.memories))}
            sub={memory && (memory.built === false ? "" : `${num(memory.saved_last_7_days)} saved · ${num(memory.recalls_last_7_days)} recalls in 7 days`)} />
          <Card {...sw("library", "Library")} big={p && (p.library?.built ? (p.library.enabled === false ? "Off" : "On") : "–")}
            sub={p && (p.library?.built ? "Your folders and docs, searched by any agent" : "")} />
          <Card {...sw("code", "Code")} big={code && (code.built ? num(code.graphs) : "–")}
            sub={code && (!code.built ? "" : `project ${code.graphs === 1 ? "graph" : "graphs"}${code.rust_indexer ? " · rust-analyzer found" : ""}`)} />
        </div>
        <div className="bar">
          <h2 className="section">Projects agents worked in</h2>
          {projectList.length > recent.length && (
            <button type="button" className="help-link" style={{ marginLeft: "auto" }} onClick={() => go("projects")}>
              All {num(projectList.length)} projects
            </button>
          )}
        </div>
        {!projects ? <span className="skel" /> : recent.length === 0 ? (
          <p className="empty">No project yet. A project appears here when an agent starts a session in it.</p>
        ) : (
          <div className="mini-projects">
            {recent.map((x) => <ProjectCard key={x.path} p={x} refresh={refresh} />)}
          </div>
        )}
        <h2 className="section">Agents</h2>
        <Agents list={memory?.agents} loading={!status} refresh={refresh} />
      </div>
      <ActivityWeek activity={activity} />
    </div>
  );
}

/** A product card. Its switch is the product's on/off setting (`footnote config set <product>.enabled`): off, agents lose its
 * tools at once and Memory's hook goes quiet; nothing is deleted. A company policy can refuse the change; its reason is shown. */
function Card({ product, title, built, enabled, refresh, big, sub }) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState(null);
  const known = built !== undefined;
  const flip = async () => {
    setBusy(true);
    setError(null);
    try {
      await footnote("config", "set", `${product}.enabled`, String(!enabled));
      await refresh(["status"]);
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };
  return (
    <section className={`card sq lit${known && (!built || !enabled) ? " muted" : ""}`}>
      <h2>
        <span className={known && built && enabled ? "dot" : "dot off"} />
        {title}
        {known && (built ? (
          <Switch checked={enabled} label={`${title} on`} onChange={flip} disabled={busy} />
        ) : (
          <span className="state">Not in this build</span>
        ))}
      </h2>
      {big === undefined ? <span className="skel big" /> : <div className="big">{big}</div>}
      {sub === undefined ? <span className="skel" /> : (
        <div className="sub">{known && built && !enabled ? "Off: agents get none of its tools. Nothing is deleted." : sub}</div>
      )}
      {error && <div className="sub warn" role="alert">{error}</div>}
    </section>
  );
}

/** Each agent as a glass chip: green when Memory's hooks and MCP server are both connected, amber when one is missing,
 * red when both are. The repair button reconnects the selected agent. */
function Agents({ list, loading, refresh }) {
  const [busy, setBusy] = useState(false);
  if (loading) return <span className="skel" />;
  if (!list?.length)
    return (
      <p className="empty">
        No agent connected. Run <code>footnote install --memory</code> to connect Claude Code, Codex and others.
      </p>
    );
  const repair = async (agent, name) => {
    setBusy(true);
    try {
      await footnote("install", "--memory", "--agent", agent);
      toast(`Reconnected ${name}. Restart it to load the hooks.`);
      await refresh?.(["status"]);
    } catch (e) {
      toast(String(e), "warn");
    } finally {
      setBusy(false);
    }
  };
  const pict = (on, Icon, what) => (
    <Tip tip={`${what}: ${on ? "connected" : "missing"}`}>
      <span className={`stat idle${on ? " on" : " miss"}`} role="img" aria-label={`${what} ${on ? "connected" : "missing"}`} tabIndex={0}>
        <span className="stat-ic"><Icon size={13} strokeWidth={1.9} aria-hidden="true" /></span>
      </span>
    </Tip>
  );
  return (
    <div className="agents">
      {list.map((a) => {
        const name = AGENTS[a.agent] ?? a.agent;
        const missing = [!a.hooks && "hooks", !a.mcp_server && "MCP server"].filter(Boolean);
        const cov = a.hook_coverage;
        const missed = cov?.missed ?? 0;
        const silentDrop = Boolean(a.hooks && cov?.silent_drop);
        const health = missing.length === 0 ? (a.hooks_untrusted || silentDrop ? "part" : "ok") : missing.length === 1 ? "part" : "off";
        return (
          <div key={a.agent} className={`agent surface sq lit ${health}`}>
            <b>{name}</b>
            {a.hooks && a.hooks_untrusted ? (
              <Tip tip={`${name} has not trusted Footnote's hooks yet, so it skips them: no memories and no lean commands. Click to open ${name}: it lists the hooks that need review at start; trust Footnote's.`}>
                <button type="button" className="stat idle warn" onClick={() => openCodex().catch((e) => toast(String(e), "warn"))}
                  aria-label={`Memory hooks not trusted by ${name}. Open ${name} to review and trust them`}>
                  <span className="stat-ic"><Webhook size={13} strokeWidth={1.9} aria-hidden="true" /></span>
                </button>
              </Tip>
            ) : silentDrop ? (
              <Tip tip={`No hook runs recorded across ${missed} recent ${name} ${missed === 1 ? "session" : "sessions"} (last ${cov.window_days ?? 7} days). Run footnote install --memory or check ${name}'s hook settings.`}>
                <span className="stat idle warn" role="img"
                  aria-label={`Memory hooks missed ${missed} recent ${name} ${missed === 1 ? "session" : "sessions"}`} tabIndex={0}>
                  <span className="stat-ic"><Webhook size={13} strokeWidth={1.9} aria-hidden="true" /></span>
                </span>
              </Tip>
            ) : pict(a.hooks, Webhook, "Memory hooks")}
            {pict(a.mcp_server, Plug, "MCP server")}
            {missing.length > 0 && (
              <Tip tip={busy ? "Reconnecting…" : `Reconnect: install the missing ${missing.join(" and ")} for ${name}`}>
                <button type="button" className="ic-btn fix" disabled={busy} onClick={() => repair(a.agent, name)}
                  aria-label={`Reconnect ${name}: install the missing ${missing.join(" and ")}`}>
                  {busy ? <RefreshCw size={14} strokeWidth={1.9} className="spin" aria-hidden="true" /> : <Wrench size={14} strokeWidth={1.9} aria-hidden="true" />}
                </button>
              </Tip>
            )}
          </div>
        );
      })}
    </div>
  );
}

export function Problem({ error, retry }) {
  const missing = error === "ENGINE_MISSING";
  return (
    <div className="body">
      <div className="msg" role="alert">
        <h2>{missing ? "The Footnote engine was not found" : "Footnote could not read its data"}</h2>
        {missing ? (
          <p>
            Install <code>footnote</code>, or set <code>FOOTNOTE_BIN</code> to its path, then try again.
          </p>
        ) : (
          <p className="mono">{error}</p>
        )}
        <div className="actions">
          {missing && (
            <button type="button" className="btn primary" onClick={() => openSupport("install")}>Get Footnote</button>
          )}
          <button type="button" className="btn" onClick={retry}>Try again</button>
        </div>
      </div>
    </div>
  );
}

export default Overview;
