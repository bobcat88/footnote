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

/** Filter out doc-site databases already shown above, and count stale/missing registrations. */
export function partitionOwnCorpora(corporaList, docsList) {
  const docPaths = new Set((docsList ?? []).map((d) => sameCorpusPath(d?.db ?? "")));
  const own = (corporaList ?? []).filter((c) => !docPaths.has(sameCorpusPath(c?.path ?? "")));
  const missingCount = own.filter((c) => !c.exists).length;
  return { own, missingCount };
}
