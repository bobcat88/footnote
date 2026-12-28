import { cloneElement, isValidElement, useCallback, useEffect, useId, useLayoutEffect, useRef, useState } from "react";
import { Check, ChevronDown, CircleAlert, X } from "lucide-react";
import { footnote } from "./data.js";
import { clip } from "./format.js";

// The launcher's shared controls (DESIGN.md section 11, glass rework 22 Nov 2026). Each one follows a recipe from the
// design bank (`protos/css.html`): popover with entry and exit, sliding-indicator tabs, spring switch, anchored tooltip,
// height: auto reveal. Chromium (WebView2) supports all of them; under reduced motion nothing moves.

/** A CSS dashed ident from React's `useId` (":r3:" is not one). */
const useAnchor = (prefix) => `--${prefix}-${useId().replace(/[^a-zA-Z0-9_-]/g, "")}`;

/** Anchored tooltip: wraps one element and shows `tip` beside it on hover or keyboard focus. The tip lives in the top
 * layer (a manual popover), so no card or scroller clips it; the anchor places it without measuring. */
export function Tip({ tip, children, side = "top", className = "" }) {
  const anchor = useAnchor("tip");
  const id = useId();
  const ref = useRef(null);
  const wantOpen = useRef(false);
  const [mounted, setMounted] = useState(false);
  const isDisabled = isValidElement(children) && Boolean(children.props?.disabled);
  useLayoutEffect(() => {
    if (isDisabled) {
      wantOpen.current = false;
      try { ref.current?.hidePopover(); } catch { /* ignore: already closed */ }
      return;
    }
    if (mounted && wantOpen.current && tip) {
      try { ref.current?.showPopover(); } catch { /* ignore: already open or detached */ }
    }
  }, [mounted, tip, isDisabled]);
  if (!tip) return children;
  const show = () => {
    if (isDisabled) return;
    wantOpen.current = true;
    if (!mounted) {
      setMounted(true);
      return;
    }
    try { ref.current?.showPopover(); } catch { /* ignore: already open or detached */ }
  };
  const hide = () => {
    wantOpen.current = false;
    try { ref.current?.hidePopover(); } catch { /* ignore: already closed */ }
  };
  const existingDesc = isValidElement(children) ? children.props?.["aria-describedby"] : undefined;
  const describedBy = existingDesc
    ? (existingDesc.split(/\s+/).includes(id) ? existingDesc : `${existingDesc} ${id}`)
    : id;
  const child = mounted && isValidElement(children) ? cloneElement(children, { "aria-describedby": describedBy }) : children;
  return (
    <span className={`tip-host ${className}`} style={mounted ? { "--anchor": anchor } : undefined} onPointerEnter={show} onPointerLeave={hide}
      onFocus={show} onBlur={hide} onKeyDown={(e) => e.key === "Escape" && hide()}>
      {child}
      {mounted && (
        <div ref={ref} id={id} role="tooltip" popover="manual" className={`tip tip-${side}`} style={{ "--anchor": anchor }}>{tip}</div>
      )}
    </span>
  );
}

/** Popover menu in place of a native `<select>`. `options`: [{ value, label, hint }]. */
export function Select({ value, options, onChange, label, icon: Icon, className = "" }) {
  const anchor = useAnchor("sel");
  const menu = useRef(null);
  const button = useRef(null);
  const [open, setOpen] = useState(false);
  const current = options.find((o) => o.value === value) ?? options[0];
  const items = () => [...(menu.current?.querySelectorAll("[role='option']") ?? [])];
  const close = (refocus = true) => {
    menu.current?.hidePopover?.();
    if (refocus) button.current?.focus();
  };
  const pick = (v) => {
    onChange(v);
    close();
  };
  const onToggle = (e) => {
    const isOpen = e.newState === "open";
    setOpen(isOpen);
    if (isOpen) requestAnimationFrame(() => (items().find((el) => el.getAttribute("aria-selected") === "true") ?? items()[0])?.focus());
  };
  const onKey = (e) => {
    const list = items();
    const at = list.indexOf(document.activeElement);
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      if (!list.length) return;
      const nextIdx = at === -1
        ? (e.key === "ArrowDown" ? 0 : list.length - 1)
        : (at + (e.key === "ArrowDown" ? 1 : list.length - 1)) % list.length;
      list[nextIdx]?.focus();
    } else if (e.key === "Home" || e.key === "End") {
      e.preventDefault();
      list[e.key === "Home" ? 0 : list.length - 1]?.focus();
    } else if (e.key === "Escape") {
      e.preventDefault();
      close();
    } else if (e.key === "Tab") close(false);
  };
  return (
    <>
      <button ref={button} type="button" className={`select ${className}`} popoverTarget={`${anchor}-m`} aria-haspopup="listbox"
        aria-expanded={open} aria-label={label ? `${label}: ${current?.label}` : undefined} style={{ "--anchor": anchor }}>
        {Icon && <Icon size={14} strokeWidth={1.75} aria-hidden="true" className="select-ic" />}
        <span className="select-val">{current?.label}</span>
        <ChevronDown size={14} strokeWidth={1.75} aria-hidden="true" className="select-chev" />
      </button>
      <div ref={menu} id={`${anchor}-m`} popover="auto" className="menu lglass" role="listbox" aria-label={label}
        style={{ "--anchor": anchor }} onToggle={onToggle} onKeyDown={onKey}>
        <Scroll compact className="menu-scroll">
          {options.map((o) => (
            <button key={String(o.value)} type="button" role="option" aria-selected={o.value === value} className="menu-item"
              onClick={() => pick(o.value)}>
              <Check size={14} strokeWidth={2} aria-hidden="true" className="menu-check" />
              <span className="menu-lbl">{o.label}</span>
              {o.hint != null && <span className="menu-hint">{o.hint}</span>}
            </button>
          ))}
        </Scroll>
      </div>
    </>
  );
}

/** Segmented tabs whose pill slides to the selected one. `options`: [[value, label]]. */
export function Tabs({ value, options, onChange, label, className = "" }) {
  const anchor = useAnchor("tabs");
  const onKey = (e) => {
    if (e.key !== "ArrowLeft" && e.key !== "ArrowRight") return;
    e.preventDefault();
    const at = options.findIndex(([v]) => v === value);
    const next = options[(at + (e.key === "ArrowRight" ? 1 : options.length - 1)) % options.length][0];
    onChange(next);
    requestAnimationFrame(() => e.currentTarget?.querySelector("[aria-selected='true']")?.focus());
  };
  return (
    <div className={`tabs ${className}`} role="tablist" aria-label={label} style={{ "--anchor": anchor }} onKeyDown={onKey}>
      {options.map(([v, text]) => (
        <button key={v} type="button" role="tab" aria-selected={value === v} tabIndex={value === v ? 0 : -1} className="tab"
          onClick={() => onChange(v)}>
          {text}
        </button>
      ))}
      <span className="tab-ind" aria-hidden="true" />
    </div>
  );
}

/** The spring switch (a `role="switch"` button; the knob overshoots on a `linear()` spring). */
export function Switch({ checked, onChange, label, labelledBy, disabled, innerRef }) {
  return (
    <button ref={innerRef} type="button" role="switch" aria-checked={checked} aria-label={label} aria-labelledby={labelledBy}
      className="switch" disabled={disabled} onClick={() => onChange(!checked)}>
      <span aria-hidden="true" />
    </button>
  );
}

export function useArmedConfirm({ disabled, resetKey, timeoutMs = 4000, confirmAfterMs = 0 }) {
  const [armed, setArmed] = useState(false);
  const armedAt = useRef(0);
  const repeating = useRef(false);
  useEffect(() => { if (disabled) setArmed(false); }, [disabled]);
  useEffect(() => { setArmed(false); }, [resetKey]);
  useEffect(() => {
    if (!armed) return;
    const t = setTimeout(() => setArmed(false), timeoutMs);
    return () => clearTimeout(t);
  }, [armed, timeoutMs]);
  const onKeyDown = (e) => {
    if (e.repeat) repeating.current = true;
    if (e.key === "Escape") setArmed(false);
  };
  const onKeyUp = () => { repeating.current = false; };
  const confirm = (e, action) => {
    if (disabled || (confirmAfterMs && repeating.current)) return;
    if (!armed) { armedAt.current = e.timeStamp; setArmed(true); }
    else if (!confirmAfterMs || (e.detail <= 1 && e.timeStamp - armedAt.current >= confirmAfterMs)) {
      setArmed(false);
      action();
    }
  };
  return { armed, disarm: () => setArmed(false), onKeyDown, onKeyUp, confirm };
}

/** A small trash button: the first click arms it (lid lifts, it takes the danger colour), the second does it. It disarms
 * itself after a few seconds or when focus leaves. */
/** `disabled`: off without the busy look (another action holds the row, such as a search index build). */
export function Trash({ onConfirm, busy, disabled = false, what = "this", size = 28 }) {
  const { armed, disarm, confirm } = useArmedConfirm({ disabled: busy || disabled });
  const label = busy ? `Removing ${what}` : armed ? `Click again to remove ${what}` : `Remove ${what}`;
  return (
    <Tip tip={busy ? "Removing…" : armed ? "Click again to confirm" : `Remove ${what}`}>
      <button type="button" className={`trash${armed ? " armed" : ""}${busy ? " busy" : ""}`} aria-label={label} disabled={busy || disabled}
        style={{ "--sz": `${size}px` }} onBlur={disarm}
        onClick={(e) => {
          e.stopPropagation();
          confirm(e, onConfirm);
        }}>
        <svg viewBox="0 0 24 24" width="15" height="15" aria-hidden="true" fill="none" stroke="currentColor" strokeWidth="1.8"
          strokeLinecap="round" strokeLinejoin="round">
          <g className="lid"><path d="M4 6.5h16" /><path d="M9.5 6.5V4.8c0-.7.5-1.3 1.2-1.3h2.6c.7 0 1.2.6 1.2 1.3v1.7" /></g>
          <g className="can"><path d="M6 6.5l.9 12.2c.1 1 .9 1.8 1.9 1.8h6.4c1 0 1.8-.8 1.9-1.8L18 6.5" /><path d="M10 10.5v6M14 10.5v6" /></g>
        </svg>
      </button>
    </Tip>
  );
}

/** Approve or reject: a green check and a red cross. Hovering draws the mark again; the one clicked pulses until the
 * engine answers. `active` ("approve" | "reject" | null) syncs busy state when multiple surfaces share one action. */
export function Verdict({ onApprove, onReject, busy, active = null, what = "this", approveTip = "Approve", rejectTip = "Reject", approveDisabled = false }) {
  const [localChosen, setLocalChosen] = useState(null);
  useEffect(() => {
    if (!busy) setLocalChosen(null);
  }, [busy]);
  const chosen = active === "approve" ? "yes" : active === "reject" ? "no" : localChosen;
  const pick = (which, run) => (e) => {
    e.stopPropagation();
    if (busy) return;
    setLocalChosen(which);
    run();
  };
  const approving = Boolean(busy && chosen === "yes");
  const rejecting = Boolean(busy && chosen === "no");
  return (
    <span className="verdict">
      <Tip tip={approving ? "Approving…" : approveTip}>
        <button type="button" className={`vd yes${chosen === "yes" ? " chosen" : ""}`} disabled={busy || approveDisabled}
          aria-busy={approving || undefined}
          aria-label={approving ? `Approving ${what}` : `Approve ${what}`} onClick={pick("yes", onApprove)}>
          <svg viewBox="0 0 24 24" width="16" height="16" aria-hidden="true" fill="none" stroke="currentColor" strokeWidth="2.4"
            strokeLinecap="round" strokeLinejoin="round">
            <path pathLength="1" d="M5 12.5l4.5 4.5L19 7.5" />
          </svg>
        </button>
      </Tip>
      <Tip tip={rejecting ? "Rejecting…" : rejectTip}>
        <button type="button" className={`vd no${chosen === "no" ? " chosen" : ""}`} disabled={busy}
          aria-busy={rejecting || undefined}
          aria-label={rejecting ? `Rejecting ${what}` : `Reject ${what}`} onClick={pick("no", onReject)}>
          <svg viewBox="0 0 24 24" width="16" height="16" aria-hidden="true" fill="none" stroke="currentColor" strokeWidth="2.4"
            strokeLinecap="round">
            <path pathLength="1" d="M7 7l10 10" />
            <path pathLength="1" d="M17 7L7 17" />
          </svg>
        </button>
      </Tip>
    </span>
  );
}

/** A path as a drive squircle and its last `keep` segments: `D:/Projets/Footnote` -> { drive: "D", tail: "~\\Footnote" }. */
export function splitPath(path, keep = 1) {
  const norm = String(path ?? "").replace(/\//g, "\\");
  const m = norm.match(/^([a-zA-Z]):\\?(.*)$/);
  const drive = m ? m[1].toUpperCase() : null;
  const parts = (m ? m[2] : norm).split("\\").filter(Boolean);
  const kept = parts.slice(-keep);
  const tail = parts.length > keep ? `~\\${kept.join("\\")}` : `\\${kept.join("\\")}`;
  return { drive, tail };
}

/** The drive squircle and the shortened path, the full path in a tooltip. Clickable when `onOpen` is given. */
export function PathPill({ path, keep = 1, onOpen, missing }) {
  const { drive, tail } = splitPath(path, keep);
  const body = (
    <>
      {drive && <span className="drive" aria-hidden="true">{drive}</span>}
      <span className="path-tail">{tail}</span>
    </>
  );
  return (
    <Tip tip={<span className="mono">{path}{missing ? " (missing)" : onOpen ? " · open in file manager" : ""}</span>}>
      {onOpen ? (
        <button type="button" className={`path-pill${missing ? " missing" : ""}`} onClick={onOpen} aria-label={`Open ${path}`}>{body}</button>
      ) : (
        <span className={`path-pill${missing ? " missing" : ""}`}>{body}</span>
      )}
    </Tip>
  );
}

export { clip };

/** Reads one engine command: `{ loading }`, then `{ data }` or `{ error }`. Falsy `args` reads nothing and gives `{}`;
 * a new `round` reads again. */
export function useRead(args, round = 0, exec = footnote) {
  const [state, setState] = useState(() => (args ? { loading: true } : {}));
  const key = args ? args.join("\u0000") : "";
  useEffect(() => {
    if (!args) {
      setState((prev) => (Object.keys(prev).length === 0 ? prev : {}));
      return;
    }
    let live = true;
    setState({ loading: true });
    Promise.resolve()
      .then(() => exec(...args))
      .then(
        (data) => live && setState({ data }),
        (error) => live && setState({ error: String(error) }),
      );
    return () => { live = false; };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [key, round, exec]);
  return state;
}

/** An engine read that failed, with the missing-engine case in plain words. */
export function Failed({ error }) {
  return <p className="empty warn" role="alert">{error === "ENGINE_MISSING" ? "The Footnote engine was not found." : error}</p>;
}

/** The scroll container with a tick rail in place of the scrollbar (T3 Code's rail): the more content is off screen, the
 * more ticks; the ticks in view are lit. Clicking or dragging the rail scrolls. Wheel, keys and touch scroll natively. */
export function Scroll({ children, className = "", label, compact = false }) {
  const box = useRef(null);
  const content = useRef(null);
  const [m, setM] = useState({ ticks: 0, from: 0, to: 0, here: 0 });
  const [near, setNear] = useState(null); // the tick under the pointer, for the magnifier
  const measure = useCallback(() => {
    const el = box.current;
    if (!el) return;
    const { scrollHeight: sh, clientHeight: ch, scrollTop: st } = el;
    if (sh <= ch + 2) return setM((p) => (p.ticks === 0 ? p : { ticks: 0, from: 0, to: 0, here: 0 }));
    // About four ticks per screen of content (three in a menu), so the rail stays sparse like T3 Code's.
    const ticks = compact
      ? Math.min(20, Math.max(6, Math.round((sh / ch) * 3)))
      : Math.min(36, Math.max(8, Math.round((sh / ch) * 4)));
    const from = Math.floor((st / sh) * ticks);
    const to = Math.min(ticks - 1, Math.ceil(((st + ch) / sh) * ticks) - 1);
    const here = Math.min(ticks - 1, Math.floor(((st + ch / 2) / sh) * ticks));
    setM((p) => (p.ticks === ticks && p.from === from && p.to === to && p.here === here ? p : { ticks, from, to, here }));
  }, [compact]);
  useLayoutEffect(() => {
    const el = box.current;
    const inner = content.current;
    if (!el) return;
    let raf = 0;
    const schedule = () => {
      if (raf) return;
      raf = requestAnimationFrame(() => {
        raf = 0;
        measure();
      });
    };
    measure();
    const ro = new ResizeObserver(schedule);
    ro.observe(el);
    if (inner) ro.observe(inner);
    el.addEventListener("scroll", schedule, { passive: true });
    return () => {
      if (raf) cancelAnimationFrame(raf);
      ro.disconnect();
      el.removeEventListener("scroll", schedule);
    };
  }, [measure]);
  // The end of the scroll answers a push past it: a small bump and a faint accent glow at that edge. Pushing again within
  // half a second strengthens both, up to a light cap. Reduced motion keeps the glow only.
  const glow = useRef(null);
  const push = useRef({ n: 0, t: 0, anim: null });
  useEffect(() => {
    const el = box.current;
    if (!el) return;
    const onWheel = (e) => {
      if (!e.deltaY || el.scrollHeight <= el.clientHeight + 2) return;
      const down = e.deltaY > 0;
      const atEdge = down ? el.scrollTop + el.clientHeight >= el.scrollHeight - 1 : el.scrollTop <= 0;
      const p = push.current, now = performance.now();
      if (!atEdge) { p.n = 0; return; }
      if (p.anim?.playState === "running" && now - p.t < 120) return;
      p.n = now - p.t < 500 ? Math.min(p.n + 1, 4) : 1;
      p.t = now;
      if (matchMedia("(prefers-reduced-motion: reduce)").matches) return;
      const g = glow.current;
      g.dataset.edge = down ? "end" : "start";
      g.animate([{ opacity: 0 }, { opacity: 0.25 + p.n * 0.15 }, { opacity: 0 }], { duration: 320, easing: "ease-out" });
      const px = (2 + p.n * 1.5) * (down ? -1 : 1);
      p.anim = el.animate([{ translate: "0 0" }, { translate: `0 ${px}px` }, { translate: "0 0" }],
        { duration: 320, easing: "cubic-bezier(0.2, 0.8, 0.2, 1)" });
    };
    el.addEventListener("wheel", onWheel, { passive: true });
    return () => el.removeEventListener("wheel", onWheel);
  }, []);
  const seek = (e, smooth) => {
    const el = box.current;
    const rail = e.currentTarget.getBoundingClientRect();
    const f = Math.min(1, Math.max(0, (e.clientY - rail.top) / rail.height));
    const reduceMotion = typeof matchMedia === "function" && matchMedia("(prefers-reduced-motion: reduce)").matches;
    el.scrollTo({ top: f * el.scrollHeight - el.clientHeight / 2, behavior: smooth && !reduceMotion ? "smooth" : "instant" });
  };
  const point = (e) => {
    const r = e.currentTarget.getBoundingClientRect();
    setNear(Math.min(m.ticks - 1, Math.max(0, Math.floor(((e.clientY - r.top) / r.height) * m.ticks))));
  };
  return (
    <div className={`scroll-wrap ${className}${m.ticks > 0 ? " has-rail" : ""}${compact ? " compact" : ""}`}>
      <div
        ref={box}
        className="scroll"
        role={compact ? undefined : "region"}
        aria-label={compact ? undefined : label}
        style={compact ? undefined : { display: "flex", flexDirection: "column" }}
      >
        <div
          ref={content}
          className="scroll-content"
          style={compact ? undefined : { flex: "1 0 auto", display: "flex", flexDirection: "column", minWidth: 0 }}
        >
          {children}
        </div>
      </div>
      <i ref={glow} className="edge-glow" aria-hidden="true" />
      {m.ticks > 0 && (
        <div className="rail" aria-hidden="true"
          onPointerDown={(e) => { e.currentTarget.setPointerCapture(e.pointerId); seek(e, true); }}
          onPointerMove={(e) => { point(e); if (e.buttons === 1) seek(e, false); }}
          onPointerLeave={() => setNear(null)}>
          {Array.from({ length: m.ticks }, (_, i) => {
            const d = near === null ? 9 : Math.abs(i - near);
            const cls = [i >= m.from && i <= m.to && "on", i === m.here && "here", d < 3 && `h${d}`].filter(Boolean).join(" ");
            return <i key={i} className={cls} />;
          })}
        </div>
      )}
    </div>
  );
}

/** The lit border (design bank `protos/hover.html`): every `.lit` element near the pointer reads its position, so the
 * halo crosses neighbouring cards. One listener for the window; off for touch and under reduced motion. */
export function useSpotlight() {
  useEffect(() => {
    if (!matchMedia("(pointer: fine)").matches) return;
    const still = matchMedia("(prefers-reduced-motion: reduce)");
    let active = null;
    let frame = 0;
    let x = -9999;
    let y = -9999;
    const paint = () => {
      frame = 0;
      const target = still.matches ? null : document.elementFromPoint(x, y)?.closest(".lit");
      if (active && active !== target && active.isConnected) active.style.setProperty("--x", "-9999px");
      active = target;
      if (!active) return;
      const r = active.getBoundingClientRect();
      active.style.setProperty("--x", `${x - r.left}px`);
      active.style.setProperty("--y", `${y - r.top}px`);
    };
    const move = (e) => {
      x = e.clientX;
      y = e.clientY;
      if (!frame) frame = requestAnimationFrame(paint);
    };
    const leave = () => {
      x = y = -9999;
      if (!frame) frame = requestAnimationFrame(paint);
    };
    addEventListener("pointermove", move, { passive: true });
    document.documentElement.addEventListener("pointerleave", leave);
    return () => {
      removeEventListener("pointermove", move);
      document.documentElement.removeEventListener("pointerleave", leave);
      cancelAnimationFrame(frame);
      if (active?.isConnected) active.style.setProperty("--x", "-9999px");
    };
  }, []);
}

let toastSeq = 0;

/** A short note at the bottom of the window, from anywhere: `toast("Copied")`. `<Toasts />` shows the latest. */
export function toast(text, tone = "ok", { sticky = false, action = null } = {}) {
  const id = ++toastSeq;
  const keepOpen = Boolean(sticky || action);
  dispatchEvent(new CustomEvent("footnote-toast", { detail: { id, text, tone, sticky: keepOpen, action, at: Date.now() } }));
}

const TOAST_MS = 4200;
const TOAST_LONG_MS = 9000;
const MAX_STICKY = 3;
const toastLife = (tone) => (tone === "warn" || tone === "error" ? TOAST_LONG_MS : TOAST_MS);

/** Sticky notes (and Undo actions) stay in a small stack; the latest transient one sits above them. Hover or focus
 * pauses the transient timer, and warn/error notes last longer. */
export function Toasts() {
  const [sticky, setSticky] = useState([]);
  const [transient, setTransient] = useState(null);
  const [paused, setPaused] = useState(false);
  const left = useRef(new Map());
  useEffect(() => {
    const on = (e) => {
      const d = e.detail;
      if (d.sticky || d.action) setSticky((list) => [...list.filter((n) => n.id !== d.id), d].slice(-MAX_STICKY));
      else {
        left.current.clear();
        left.current.set(d.id, toastLife(d.tone));
        setTransient(d);
      }
    };
    addEventListener("footnote-toast", on);
    return () => removeEventListener("footnote-toast", on);
  }, []);
  const tid = transient?.id;
  useEffect(() => {
    if (tid === undefined || paused) return undefined;
    const started = Date.now();
    const remaining = left.current.get(tid) ?? 0;
    const timer = setTimeout(() => {
      left.current.delete(tid);
      setTransient((cur) => (cur?.id === tid ? null : cur));
    }, remaining);
    return () => {
      clearTimeout(timer);
      if (left.current.has(tid)) {
        left.current.set(tid, Math.max(0, remaining - (Date.now() - started)));
      }
    };
  }, [tid, paused]);
  const drop = (note) => {
    if (note === transient) {
      left.current.delete(note.id);
      setTransient(null);
    } else {
      setSticky((list) => list.filter((n) => n !== note));
    }
  };
  const stack = transient ? [...sticky, transient] : sticky;
  return (
    <div
      className="toasts"
      role="status"
      aria-live="polite"
      onMouseEnter={() => setPaused(true)}
      onMouseLeave={() => setPaused(false)}
      onFocus={() => setPaused(true)}
      onBlur={() => setPaused(false)}
    >
      {stack.map((note) => {
        const bad = note.tone === "warn" || note.tone === "error";
        return (
          <div
            key={note.id ?? note.at}
            className={`toast lglass sq${bad ? " warn" : ""}`}
          >
            {bad ? <CircleAlert size={15} strokeWidth={1.9} /> : <Check size={15} strokeWidth={2} />}
            <span>{note.text}</span>
            {note.action && (
              <button type="button" className="btn" onClick={() => { drop(note); note.action.run(); }}>{note.action.label}</button>
            )}
            {(note.sticky || note.action) && (
              <button type="button" className="mw-btn" onClick={() => drop(note)} aria-label="Dismiss"><X size={13} strokeWidth={2} /></button>
            )}
          </div>
        );
      })}
    </div>
  );
}
/** The five palettes. Afterglow is the family's own; the others are for taste and light rooms. */
export const PALETTES = [
  { id: "afterglow", name: "Afterglow" },
  { id: "graphite", name: "Graphite" },
  { id: "midnight", name: "Midnight" },
  { id: "ember", name: "Ember" },
  { id: "daylight", name: "Daylight" },
];

const KEY = "footnote.palette";
const read = () => {
  try {
    return localStorage.getItem(KEY);
  } catch {
    return null;
  }
};

/** Apply the saved palette before the first paint. */
export function applySavedPalette() {
  const p = read();
  document.documentElement.dataset.palette = PALETTES.some((x) => x.id === p) ? p : "afterglow";
}

export function usePalette() {
  const [palette, set] = useState(() => document.documentElement.dataset.palette || "afterglow");
  const choose = (id) => {
    document.documentElement.dataset.palette = id;
    try {
      localStorage.setItem(KEY, id);
    } catch {
      /* ignore: private mode, choice lasts this session */
    }
    set(id);
  };
  return [palette, choose];
}
