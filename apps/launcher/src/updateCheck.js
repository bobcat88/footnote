// The Launcher's automatic update check (#346): one request to GitLab's releases 4 s after start and every six hours.
// `launcher.update_check` turns those off; the update button always checks when clicked.

export const UPDATE_CHECK_KEY = "launcher.update_check";
export const UPDATE_CHECK_EVENT = "footnote:update-check";

/** `config get launcher.update_check` result -> do the automatic checks run? A failed or odd read counts as on. */
export function autoCheckOn(opt) {
  return opt?.value !== false;
}

/** Tooltip of the idle update button. */
export function idleUpdateTip(version, auto) {
  return `Check for updates${auto ? "" : " (automatic checks off)"} · ${version ?? ""}`;
}

export function updateCheckToast(on) {
  return on ? "Automatic update checks on" : "Automatic update checks off: use the update button to check";
}

/** Tell the `Updater` the option changed so it takes effect without a restart. */
export function announceUpdateCheck(value, target = typeof window !== "undefined" ? window : null) {
  target?.dispatchEvent(new CustomEvent(UPDATE_CHECK_EVENT, { detail: { value: Boolean(value) } }));
}

/** States where an update is being fetched or waits to install: a check result must not replace them (#632). */
export function holdsUpdate(state) {
  return state === "downloading" || state === "ready" || state === "installing";
}

/** The `Updater` state after a check fails: an error to retry, unless a download or install is under way. */
export function checkFailed(x, error) {
  return holdsUpdate(x.state) ? x : { ...x, state: "error", error: String(error), retry: "check" };
}
