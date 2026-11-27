// Pure release-notes extractor for the updater hover card. Tested directly under `node --test`.

/** Cut text to `max` characters on a word, with an ellipsis. */
export function clip(text, max) {
  const s = String(text ?? "");
  if (s.length <= max) return s;
  const cut = s.slice(0, max);
  const space = cut.lastIndexOf(" ");
  return `${(space > max * 0.6 ? cut.slice(0, space) : cut).replace(/[\s,.;:–-]+$/, "")}…`;
}

function parseFenceOpen(line) {
  const m = line.match(/^[ ]{0,3}(`{3,}|~{3,})/);
  if (!m) return null;
  const ch = m[1][0];
  if (ch === "`" && line.slice(m[0].length).includes("`")) return null;
  return { ch, len: m[1].length };
}

function isFenceClose(line, fence) {
  const m = line.replace(/\r$/, "").match(/^[ ]{0,3}(`{3,}|~{3,})[ \t]*$/);
  return Boolean(m && m[1][0] === fence.ch && m[1].length >= fence.len);
}

function findClosingTicks(src, from, len) {
  let j = from;
  while (j < src.length) {
    if (src[j] === "\n" && (src[j + 1] === "\n" || src.slice(j + 1, j + 3) === "\r\n")) return -1;
    if (src[j] === "\r" && src[j + 1] === "\n" && (src[j + 2] === "\n" || src.slice(j + 2, j + 4) === "\r\n")) return -1;
    if (src[j] === "`") {
      let run = 0;
      while (src[j + run] === "`") run += 1;
      if (run === len) return j + run;
      j += run;
      continue;
    }
    j += 1;
  }
  return -1;
}

/** Remove HTML comments (`<!-- ... -->`) and `<details>...</details>` blocks (including nested ones), ignoring code. */
function stripHidden(md) {
  const src = String(md ?? "");
  let out = "";
  let i = 0;
  let atLineStart = true;
  let fence = null;
  let detailsDepth = 0;
  let detailsStart = 0;

  while (i < src.length) {
    if (detailsDepth === 0 && atLineStart) {
      const nl = src.indexOf("\n", i);
      const lineEnd = nl === -1 ? src.length : nl;
      const line = src.slice(i, lineEnd);
      const nextFence = fence ? (isFenceClose(line, fence) ? null : fence) : parseFenceOpen(line);
      if (fence || nextFence) {
        fence = nextFence;
        out += nl === -1 ? line : `${line}\n`;
        i = nl === -1 ? src.length : nl + 1;
        atLineStart = true;
        continue;
      }
    }

    const lt = src.indexOf("<", i);
    const nl = detailsDepth === 0 ? src.indexOf("\n", i) : -1;
    const bt = detailsDepth === 0 ? src.indexOf("`", i) : -1;

    let pos = -1;
    for (const candidate of [lt, nl, bt]) {
      if (candidate !== -1 && (pos === -1 || candidate < pos)) pos = candidate;
    }
    if (pos === -1) {
      if (detailsDepth === 0) out += src.slice(i);
      break;
    }
    if (detailsDepth === 0 && pos > i) out += src.slice(i, pos);

    if (pos === nl) {
      out += "\n";
      i = pos + 1;
      atLineStart = true;
      continue;
    }

    if (pos === bt) {
      let run = 0;
      while (src[pos + run] === "`") run += 1;
      const end = findClosingTicks(src, pos + run, run);
      const sliceEnd = end !== -1 ? end : pos + run;
      out += src.slice(pos, sliceEnd);
      i = sliceEnd;
      atLineStart = false;
      continue;
    }

    if (src.startsWith("<!--", pos)) {
      const end = src.indexOf("-->", pos + 4);
      if (end !== -1) {
        if (detailsDepth === 0 && src.slice(pos, end + 3).includes("\n")) {
          out += "\n";
        }
        i = end + 3;
        atLineStart = false;
        continue;
      }
    }

    const tail = src.slice(pos);
    const openMatch = tail.match(/^<details(?=\s|>|\/)/i);
    if (openMatch) {
      const gt = src.indexOf(">", pos + openMatch[0].length);
      if (gt !== -1) {
        if (src[gt - 1] !== "/") {
          if (detailsDepth === 0) detailsStart = pos;
          detailsDepth += 1;
        }
        i = gt + 1;
        atLineStart = false;
        continue;
      }
    }

    const closeMatch = tail.match(/^<\/details\s*>/i);
    if (closeMatch) {
      if (detailsDepth > 0) {
        detailsDepth -= 1;
        if (detailsDepth === 0 && src.slice(detailsStart, pos).includes("\n")) {
          out += "\n";
        }
      }
      i = pos + closeMatch[0].length;
      atLineStart = false;
      continue;
    }

    if (detailsDepth === 0) out += "<";
    i = pos + 1;
    atLineStart = false;
  }

  return out;
}

/** The release's top-level bullet points (outside `<details>` and HTML comments), with `**bold**` kept. */
export function whatsNew(md) {
  // Top-level bullets only, each with its wrapped continuation lines; nested bullets and `<details>` stay on the release page.
  const items = [];
  let open = false;
  let fence = null;
  for (const line of stripHidden(md).split(/\r?\n/)) {
    if (fence) {
      if (isFenceClose(line, fence)) fence = null;
      open = false;
      continue;
    }
    const opened = parseFenceOpen(line);
    if (opened) {
      fence = opened;
      open = false;
      continue;
    }
    if (/^[-*] /.test(line)) {
      items.push(line.slice(2).trim());
      open = true;
    } else if (open && /^\s+\S/.test(line) && !/^\s+[-*] /.test(line)) {
      items[items.length - 1] += ` ${line.trim()}`;
    } else {
      open = false;
    }
  }
  const tidy = (t) => {
    const clean = t.replace(/\s*\([^()]*#\d+[^()]*\)/g, "").replace(/`/g, "").replace(/\s+/g, " ").trim();
    const s = clip(clean, 170).replace(/:$/, "");
    // A cut can leave one `**` without its pair: drop that one only.
    return (s.match(/\*\*/g) ?? []).length % 2 ? s.replace(/\*\*(?!.*\*\*)/, "") : s;
  };
  return { shown: items.slice(0, 6).map(tidy), more: Math.max(0, items.length - 6) };
}
