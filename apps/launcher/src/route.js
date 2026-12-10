export const LAST_ROUTE_KEY = "footnote.lastRoute";

/** Parse `#/code/symbol?mock=1` into `[screen, view]` if `screen` is in `validScreens` (applying `aliases`), else `null`. */
export function parseExplicitRoute(hash, validScreens, aliases = {}) {
  const raw = String(hash ?? "").replace(/^#\/?/, "").split("?")[0].trim();
  if (!raw) return null;
  const [rawName, view] = raw.split("/");
  const name = Object.hasOwn(aliases, rawName) ? aliases[rawName] : rawName;
  if (!Object.hasOwn(validScreens, name)) return null;
  return view ? [name, view] : [name];
}

/** Parse a hash route, falling back to `["overview"]` when missing or unknown. */
export function parseRoute(hash, validScreens, aliases = {}) {
  return parseExplicitRoute(hash, validScreens, aliases) ?? ["overview"];
}

/** Format `[screen, view]` as `"screen"` or `"screen/view"`. */
export function formatRoute(screen, view) {
  return view ? `${screen}/${view}` : screen;
}

/** Resolve the initial `[screen, view]` on window mount: explicit URL hash wins, then saved route, then overview. */
export function resolveInitialRoute(hash, savedRoute, validScreens, aliases = {}) {
  const explicit = parseExplicitRoute(hash, validScreens, aliases);
  if (explicit) return explicit;
  if (savedRoute) {
    const saved = parseExplicitRoute(savedRoute, validScreens, aliases);
    if (saved) return saved;
  }
  return ["overview"];
}

export function loadLastRoute(storage = typeof localStorage !== "undefined" ? localStorage : null) {
  try {
    return storage?.getItem(LAST_ROUTE_KEY) ?? null;
  } catch {
    return null;
  }
}

export function saveLastRoute(routeStr, storage = typeof localStorage !== "undefined" ? localStorage : null) {
  try {
    storage?.setItem(LAST_ROUTE_KEY, routeStr);
  } catch {
    /* ignore: storage write unavailable */
  }
}
