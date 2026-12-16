import { num } from "../format.js";

export const CPP_MODULE_DISMISSED_KEY = "footnote.code.cppModuleDismissed";

function defaultStorage() {
  return typeof localStorage !== "undefined" ? localStorage : null;
}

/** Load the set of project paths where the C++ module offer was dismissed. */
export function loadDismissedCppProjects(storage = defaultStorage()) {
  try {
    const raw = storage?.getItem?.(CPP_MODULE_DISMISSED_KEY);
    if (!raw) return new Set();
    const parsed = JSON.parse(raw);
    if (!Array.isArray(parsed)) return new Set();
    return new Set(parsed.filter((p) => typeof p === "string" && p.length > 0));
  } catch {
    return new Set();
  }
}

/** Persist "Not now" dismissal for a project path and return the updated set. */
export function dismissCppProject(storage = defaultStorage(), projectPath) {
  const next = loadDismissedCppProjects(storage);
  if (typeof projectPath !== "string" || projectPath.length === 0) return next;
  next.add(projectPath);
  try {
    storage?.setItem?.(CPP_MODULE_DISMISSED_KEY, JSON.stringify([...next]));
  } catch {
    /* ignore: localStorage unavailable */
  }
  return next;
}

/**
 * Whether to offer the optional `lang-cpp` module banner for a project.
 * True only when `skippedCppFiles > 0`, `!langCppInstalled`, and `projectPath` is not dismissed.
 */
export function shouldOfferCppModule({ projectPath, skippedCppFiles, langCppInstalled, dismissedProjects }) {
  if (typeof projectPath !== "string" || projectPath.length === 0) return false;
  if (typeof skippedCppFiles !== "number" || !Number.isFinite(skippedCppFiles) || skippedCppFiles <= 0) {
    return false;
  }
  if (langCppInstalled) return false;
  if (dismissedProjects instanceof Set) return !dismissedProjects.has(projectPath);
  if (Array.isArray(dismissedProjects)) return !dismissedProjects.includes(projectPath);
  return true;
}

/** Format the human-readable C++ module offer prompt for a skipped-file count. */
export function formatCppOfferMessage(skippedCppFiles) {
  const count = typeof skippedCppFiles === "number" && Number.isFinite(skippedCppFiles) && skippedCppFiles > 0
    ? Math.trunc(skippedCppFiles)
    : 0;
  const noun = count === 1 ? "file" : "files";
  return `This project has ${num(count)} C++ ${noun}. Download the C++ module (~3.4 MB) to graph them?`;
}
