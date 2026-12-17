export async function defaultOpenSource({ root, path, line }) {
  const reference = line && line > 0 ? `${path}:${line}` : path;
  if (typeof window !== "undefined" && "__TAURI_INTERNALS__" in window) {
    const { invoke } = await import("@tauri-apps/api/core");
    return invoke("open_source_location", { root, path, line: line ?? null });
  }
  return {
    status: "no_editor",
    opened: false,
    fallback_copy: true,
    reference,
    message: "No editor configured; copied reference instead.",
  };
}

export async function openOrCopySource({ root, path, line, openSource = defaultOpenSource, onNotice }) {
  const fallbackRef = line && line > 0 ? `${path}:${line}` : path;
  try {
    const res = await openSource({ root, path, line: line ?? null });
    if (res?.opened) {
      onNotice?.(`Opened ${res.reference || fallbackRef}`);
      return res;
    }
    const refText = res?.reference || fallbackRef;
    navigator?.clipboard?.writeText?.(refText).catch(() => {});
    onNotice?.(`${res?.message || "Could not open file"} — copied ${refText}`);
    return res ?? { opened: false, fallback_copy: true, reference: refText };
  } catch (err) {
    navigator?.clipboard?.writeText?.(fallbackRef).catch(() => {});
    onNotice?.(`${String(err)} — copied ${fallbackRef}`);
    return { opened: false, fallback_copy: true, reference: fallbackRef, message: String(err) };
  }
}
