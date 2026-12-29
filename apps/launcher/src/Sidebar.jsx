import { useState } from "react";
import { Activity as ActivityIcon, BarChart3, BookOpen, Brain, Building2, Cpu, FolderGit2, GitCommitHorizontal, GitFork, Inbox, LayoutDashboard, Plug, Search as SearchIcon, Sparkles, Webhook, Wrench } from "lucide-react";
import { mb, num, shortDate } from "./data.js";
import { NAV_GROUPS, SETUP_ITEMS } from "./nav.js";
import { buildRailKpis, nextRailKpiId } from "./railKpi.js";
import { Scroll, Tip } from "./ui.jsx";

const RAIL_KPI_KEY = "footnote.rail.kpi";
const RAIL_KPI_ICON = {
  memories: Brain,
  recalls: ActivityIcon,
  graphs: GitFork,
  dirty: GitCommitHorizontal,
};

/** A product is live when it is in this build and switched on (the dot beside its name). */
const live = (p) => p !== undefined && p.built !== false && p.enabled !== false;

const graphs = (n) => (n === undefined ? "" : n === 1 ? "1 graph" : `${num(n)} graphs`);

function RailKpiBubble({ status, projects }) {
  const kpis = buildRailKpis(status, projects);
  const [kpiId, setKpiId] = useState(() => {
    try {
      return localStorage.getItem(RAIL_KPI_KEY) || "memories";
    } catch {
      return "memories";
    }
  });
  const kpi = kpis.find((x) => x.id === kpiId) ?? kpis[0];
  const Icon = RAIL_KPI_ICON[kpi.id] ?? Brain;
  const cycle = () => {
    const next = nextRailKpiId(kpis, kpi.id);
    setKpiId(next);
    try {
      localStorage.setItem(RAIL_KPI_KEY, next);
    } catch {
      /* ignore: localStorage unavailable */
    }
  };
  return (
    <div className="rail-kpi-wrap">
      <Tip tip={`${kpi.detail} · Click to switch`} side="right">
        <button
          type="button"
          className={`rail-kpi stat${kpi.tone === "bad" ? " bad" : " on"} tone-${kpi.tone}`}
          onClick={cycle}
          aria-label={`${kpi.detail}. Click to switch KPI`}
        >
          <span className="stat-ic" aria-hidden="true">
            <Icon size={13} strokeWidth={1.9} />
          </span>
          <b className="rail-kpi-val">{kpi.value}</b>
        </button>
      </Tip>
    </div>
  );
}

export function Sidebar({ status, projects, inboxCounts, screen, go, collapsed, options, updater }) {
  const memory = status?.products?.memory;
  const library = status?.products?.library;
  const code = status?.products?.code;
  const models = status?.models?.models ?? [];
  const onDisk = models.reduce((sum, m) => sum + (m.installed ? m.bytes ?? 0 : 0), 0);
  const badge = (text, product) => (
    <span className="n">
      {text}
      {product !== undefined && <span className={live(product) ? "dot" : "dot off"} />}
    </span>
  );
  const item = (name, Icon, label, extra, tipText, hasPip = false) => {
    const btn = (
      <button
        key={name}
        type="button"
        className="item"
        aria-current={screen === name ? "page" : undefined}
        aria-label={collapsed ? (typeof label === "string" ? label : tipText) : undefined}
        onClick={() => go(name)}
      >
        <Icon size={collapsed ? 16 : 15} strokeWidth={1.75} className="nav-ic" aria-hidden="true" />
        {collapsed ? (
          <>
            <span className="sr-only">{typeof label === "string" ? label : tipText}</span>
            {hasPip && <span className="inbox-rail-pip" aria-hidden="true" />}
          </>
        ) : (
          <>
            <span className="nav-lbl">{label}</span>
            {extra}
          </>
        )}
      </button>
    );
    return collapsed ? <Tip key={name} tip={tipText || label} side="right">{btn}</Tip> : btn;
  };

  const renderItem = (entry) => {
    switch (entry.id) {
      case "overview":
        return item("overview", LayoutDashboard, entry.label);
      case "search":
        return item("search", SearchIcon, entry.label, <span className="n kbd">Ctrl K</span>, "Search (Ctrl+K)");
      case "code":
        return item(
          "code",
          GitFork,
          entry.label,
          badge(graphs(code?.graphs), code),
          code?.graphs !== undefined ? `Code · ${graphs(code.graphs)}` : "Code",
        );
      case "library":
        return item(
          "library",
          BookOpen,
          entry.label,
          badge(library?.corpora ? num(library.corpora.length) : "", library),
          library?.corpora ? `Library · ${num(library.corpora.length)}` : "Library",
        );
      case "inbox": {
        const total = inboxCounts?.total ?? 0;
        const tip = inboxCounts ? `Review Inbox · ${num(total)} pending` : "Review Inbox";
        const extra = (
          <span className={`n${total > 0 ? " inbox-cnt" : ""}`}>
            {inboxCounts ? num(total) : ""}
            <span className={total > 0 ? "dot inbox-dot warn" : "dot inbox-dot"} aria-hidden="true" />
          </span>
        );
        return item("inbox", Inbox, entry.label, extra, tip, total > 0);
      }
      case "memory":
        return item(
          "memory",
          Brain,
          entry.label,
          badge(memory ? num(memory.memories) : "", memory),
          memory ? `Memory · ${num(memory.memories)}` : "Memory",
        );
      case "skills":
        return item("skills", Sparkles, entry.label);
      case "usage":
        return item("usage", BarChart3, entry.label);
      case "activity":
        return item("activity", ActivityIcon, entry.label);
      case "models":
        return item(
          "models",
          Cpu,
          entry.label,
          <span className="n">{status ? `${models.filter((m) => m.installed).length} / ${models.length}` : ""}</span>,
          status ? `Models · ${models.filter((m) => m.installed).length} / ${models.length}` : "Models",
        );
      case "plugins":
        return item("plugins", Plug, entry.label);
      case "projects": {
        const projectList = Array.isArray(projects?.projects) ? projects.projects : null;
        return item(
          "projects",
          FolderGit2,
          entry.label,
          <span className="n">{projectList ? num(projectList.length) : ""}</span>,
          projectList ? `Projects · ${num(projectList.length)}` : "Projects",
        );
      }
      default:
        return null;
    }
  };

  const setupMain = SETUP_ITEMS.filter((s) => s.id !== "enterprise");
  const enterpriseItem = SETUP_ITEMS.find((s) => s.id === "enterprise");

  return (
    <aside className={`side${collapsed ? " collapsed" : ""}`}>
      <div className="side-scroll">
        {NAV_GROUPS.map((group) => (
          <div key={group.id}>
            <h2 className="grp" aria-hidden={collapsed || undefined}>{group.label}</h2>
            <nav className="nav" aria-label={group.label}>
              {group.items.map(renderItem)}
            </nav>
          </div>
        ))}
        {collapsed && <RailKpiBubble status={status} projects={projects} />}
      </div>
      <div className="side-setup">
        <h2 className="grp" aria-hidden={collapsed || undefined}>Setup</h2>
        <nav className="nav" aria-label="Setup">
          {setupMain.map(renderItem)}
        </nav>
        {/* Last before the footer and etched into the rail: an invitation to look, not a sales banner. */}
        {enterpriseItem && (
          <nav className="nav ent-cta" aria-label={enterpriseItem.label}>
            {collapsed
              ? item("enterprise", Building2, enterpriseItem.label, null, `${enterpriseItem.label} · ${enterpriseItem.subtitle}`)
              : item(
                  "enterprise",
                  Building2,
                  <span className="ent-t"><b>{enterpriseItem.label}</b><small>{enterpriseItem.subtitle}</small></span>,
                  <span className="n" aria-hidden="true">›</span>,
                )}
          </nav>
        )}
      </div>
      <div className="foot">
        {options}
        {!collapsed && (
          <span className="foot-txt">
            <span>Free and open source</span>
            {onDisk > 0 && <span className="mono">{mb(onDisk)} of models</span>}
          </span>
        )}
        {updater}
      </div>
    </aside>
  );
}

/** Once after Footnote reopens on another version: agents keep their running MCP server (the old binary, set aside by the
 * installer) until they restart, so the note names the connected agents to restart. Remembered in this window's storage. */
export default Sidebar;
