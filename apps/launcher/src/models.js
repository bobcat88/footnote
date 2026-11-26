// Curated recommendation metadata for the Models screen (#556): no embedded benchmark numbers, just the
// active/available state, runtime format, role, licence, and concise recommendation labels. Plain JS so `npm test` can check it.

const RECOMMENDED = {
  "bekko-a8m": { tag: "Default · fastest", best: true },
  "gte-small": { tag: "Default · fastest", best: true },
  "jina-v5-nano": { tag: "Recommended for French or mixed", best: true },
};
const RANK = ["bekko-a8m", "gte-small", "jina-v5-nano"];
const CURATED = new Set(RANK);
const GGUF = new Set(["jina-v5-nano"]);

/** The cards in ranked order: active models first, then curated catalogue options, already-installed legacy models, and imported custom GGUFs. */
export function modelCards(models) {
  const cards = [];
  for (const m of models) {
    if (!CURATED.has(m.name) && !m.imported && !m.installed && !m.used_by_memory) continue;
    const rec = RECOMMENDED[m.name];
    cards.push({
      key: m.name,
      rankAs: m.name,
      name: m.name,
      model: m,
      gguf: !!m.imported || GGUF.has(m.name),
      role: m.imported ? "Imported GGUF" : m.role,
      license: m.license,
      tag: rec?.tag ?? null,
      best: !!rec?.best,
    });
  }
  const rank = (c) => (c.model?.used_by_memory ? -1 : RANK.indexOf(c.rankAs) < 0 ? RANK.length : RANK.indexOf(c.rankAs));
  return cards.sort((a, b) => rank(a) - rank(b));
}
