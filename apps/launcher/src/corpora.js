// Pure helpers for Library corpus display and missing-entry detection. Tested under `node --test`.

export const sameCorpusPath = (p) => String(p ?? "").replace(/\\/g, "/").toLowerCase();

export function corpusName(path) {
  const parts = String(path ?? "").replace(/\\/g, "/").split("/").filter(Boolean);
  const file = parts[parts.length - 1] ?? String(path ?? "");
  const parent = parts[parts.length - 2];
  return parent && (file === "latest.db" || /^\d/.test(file))
    ? `${parent} (${file.replace(/\.db$/, "")})`
    : file.replace(/\.db$/, "");
}

/** Classify an imported corpus or bundle path by extension (`"db"`, `"bundle"`, or `null`). */
export function classifyImportFile(path) {
  const clean = String(path ?? "").trim();
  if (!clean || clean.includes("://")) return null;
  const base = clean.replace(/\\/g, "/").split("/").pop() ?? "";
  const lower = base.toLowerCase();
  if (lower.endsWith(".db") && lower.length > 3) return "db";
  if (lower.endsWith(".fnbundle") && lower.length > 9) return "bundle";
  return null;
}

/** Filter out doc-site databases already shown above, and count stale/missing registrations. */
export function partitionOwnCorpora(corporaList, docsList) {
  const docPaths = new Set((docsList ?? []).map((d) => sameCorpusPath(d?.db ?? "")));
  const own = (corporaList ?? []).filter((c) => !docPaths.has(sameCorpusPath(c?.path ?? "")));
  const missingCount = own.filter((c) => !c.exists).length;
  return { own, missingCount };
}
