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

/** Filter out doc-site databases already shown above, and count the registrations known to be gone (`exists: false`).
 * `exists: null` means the engine could not check (no permission, a drive or share away): `prune --missing` keeps those,
 * so they are not counted. */
export function partitionOwnCorpora(corporaList, docsList) {
  const docPaths = new Set((docsList ?? []).map((d) => sameCorpusPath(d?.db ?? "")));
  const own = (corporaList ?? []).filter((c) => !docPaths.has(sameCorpusPath(c?.path ?? "")));
  const missingCount = own.filter((c) => c?.exists === false).length;
  return { own, missingCount };
}

/** A row's state: on disk, missing (known to be gone), or unreadable (could not be checked). */
export function corpusState(c) {
  if (c?.exists === true) return { label: "On disk", tone: "" };
  if (c?.exists === false) return { label: "Missing", tone: "warn" };
  return { label: "Unreadable", tone: "idle", tip: "Could not be checked: no permission, or its drive or share is away. Clearing missing corpora keeps it." };
}

/** Running local folder indexing jobs (`library.index`) from `footnote jobs` (#123). */
export function activeIndexJobs(jobs) {
  return (jobs ?? []).filter((j) => j?.kind === "library.index" && j?.state === "running");
}

/** Effective local corpora directory state from `footnote options` and `footnote corpora` (#123). */
export function corporaDirView(options, corporaData) {
  const opt = (options ?? []).find((o) => o?.key === "library.corpora_dir");
  const configured = String(opt?.value ?? "").trim();
  const effective = String(corporaData?.corpora_dir ?? configured).trim();
  const locked = Boolean(opt?.locked ?? corporaData?.corpora_dir_locked);
  const reason = opt?.reason ?? corporaData?.corpora_dir_reason ?? null;
  const path = locked && configured ? configured : (effective || configured || null);
  return { path, isCustom: Boolean(configured), locked, reason };
}
