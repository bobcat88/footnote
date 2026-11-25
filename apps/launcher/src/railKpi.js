import { compactNum, num } from "./format.js";

/** Single KPI items cycled by the collapsed lateral rail bubble. */
export function buildRailKpis(status, projects) {
  const memory = status?.products?.memory;
  const code = status?.products?.code;
  const dirtyCount = (projects?.projects ?? []).filter(
    (p) => p.exists !== false && (p.git?.uncommitted ?? 0) > 0,
  ).length;

  return [
    {
      id: "memories",
      label: "MEM",
      value: memory ? compactNum(memory.memories ?? 0, 1000) : "–",
      tone: "acc",
      detail: memory
        ? `${num(memory.memories ?? 0)} memories · ${num(memory.saved_last_7_days ?? 0)} saved this week`
        : "Memories",
    },
    {
      id: "recalls",
      label: "7D",
      value: memory ? compactNum(memory.recalls_last_7_days ?? 0, 1000) : "–",
      tone: "c2",
      detail: memory ? `${num(memory.recalls_last_7_days ?? 0)} recalls in 7 days` : "7-day recalls",
    },
    {
      id: "graphs",
      label: "CODE",
      value: code?.built ? compactNum(code.graphs ?? 0, 1000) : "–",
      tone: "ok",
      detail: code?.built ? `${num(code.graphs ?? 0)} code ${code.graphs === 1 ? "graph" : "graphs"}` : "Code graphs",
    },
    {
      id: "dirty",
      label: "GIT",
      value: projects ? compactNum(dirtyCount, 1000) : "–",
      tone: dirtyCount > 0 ? "bad" : "ok",
      detail: projects
        ? dirtyCount > 0
          ? `${num(dirtyCount)} ${dirtyCount === 1 ? "project" : "projects"} with uncommitted changes`
          : "Every project is committed"
        : "Git status",
    },
  ];
}

/** Return the next KPI id in the cycle, wrapping to the first item. */
export function nextRailKpiId(list, currentId) {
  if (!list.length) return currentId;
  const at = list.findIndex((x) => x.id === currentId);
  return list[(at + 1) % list.length].id;
}
