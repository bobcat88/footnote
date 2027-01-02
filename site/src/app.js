const motion = matchMedia("(prefers-reduced-motion: reduce)");

const orbControllers = [];
let heroOrb = null;

const orbCanvases = [...document.querySelectorAll("#stream, canvas[data-orb]")];
// Decorative canvases start once the page has loaded and the browser is idle, so text, fonts and layout get the main thread first.
if (orbCanvases.length) {
  const start = () => {
    const needsStream = orbCanvases.some(c => !c.dataset.scene);
    const needsScenes = orbCanvases.some(c => c.dataset.scene);
    const pStream = needsStream ? import("./stream.js") : Promise.resolve(null);
    const pScenes = needsScenes ? import("./scenes.js") : Promise.resolve(null);
    Promise.all([pStream, pScenes]).then(([streamMod, scenesMod]) => {
      for (const c of orbCanvases) {
        if (c.dataset.scene && scenesMod) {
          scenesMod.initScene(c, motion);
        } else if (streamMod) {
          const ctrl = streamMod.initStream(c, motion);
          orbControllers.push(ctrl);
          if (c.id === "stream") heroOrb = ctrl;
        }
        c.classList.add("on");
      }
    }).catch(() => {});
  };
  const idle = () => ("requestIdleCallback" in window ? requestIdleCallback(start, { timeout: 1500 }) : setTimeout(start, 200));
  document.readyState === "complete" ? idle() : addEventListener("load", idle, { once: true });
}

// Highlight corresponding orb cluster when product tabs or product cards are activated.
function selectOrbCluster(name) {
  const streamEl = document.getElementById("stream");
  if (streamEl) streamEl.dataset.cluster = name;
  if (heroOrb) heroOrb.setCluster(name);
  const note = document.getElementById("orb-caption");
  const btns = [...document.querySelectorAll(".orb-tabs [role='tab']")];
  const active = btns.find(b => b.dataset.cluster === name);
  if (active && note && active.dataset.caption) note.textContent = active.dataset.caption;
}

document.querySelectorAll(".orb-tabs").forEach(list => {
  const tabs = [...list.querySelectorAll('[role="tab"]')];
  const pick = (idx, focusTab = false) => {
    const i = ((idx % tabs.length) + tabs.length) % tabs.length;
    list.dataset.active = String(i);
    tabs.forEach((t, k) => {
      const on = k === i;
      t.setAttribute("aria-selected", String(on));
      t.tabIndex = on ? 0 : -1;
    });
    selectOrbCluster(tabs[i].dataset.cluster);
    if (focusTab) tabs[i].focus();
  };
  tabs.forEach((tab, i) => {
    tab.addEventListener("click", () => pick(i, false));
    tab.addEventListener("pointerenter", () => { if (!motion.matches) pick(i, false); });
    tab.addEventListener("keydown", e => {
      if (e.key === "ArrowRight") { e.preventDefault(); pick(i + 1, true); }
      else if (e.key === "ArrowLeft") { e.preventDefault(); pick(i - 1, true); }
      else if (e.key === "Home") { e.preventDefault(); pick(0, true); }
      else if (e.key === "End") { e.preventDefault(); pick(tabs.length - 1, true); }
    });
  });
});

document.querySelectorAll(".pcard[data-cluster]").forEach(card => {
  const sync = () => selectOrbCluster(card.dataset.cluster);
  card.addEventListener("pointerenter", sync);
  card.addEventListener("focusin", sync);
});

// Subtle reveal transform on scroll; .rv stays opacity: 1 at rest per DESIGN.md.
if (!motion.matches && "IntersectionObserver" in window) {
  const io = new IntersectionObserver(es => es.forEach(e => {
    if (e.isIntersecting) { e.target.classList.add("in"); io.unobserve(e.target); }
  }), { threshold: .12 });
  document.querySelectorAll(".cards,.intro,.blocks,.list").forEach(g => [...g.children].forEach((n, i) => {
    n.classList.add("rv");
    n.style.setProperty("--i", i % 3);
    io.observe(n);
  }));
  const vo = new IntersectionObserver(es => es.forEach(e => {
    if (e.isIntersecting) {
      e.target.classList.add("in");
      e.target.querySelectorAll(".bars").forEach(b => b.classList.add("in"));
      vo.unobserve(e.target);
    }
  }), { threshold: .18 });
  document.querySelectorAll(".chart,.timeline,.flow-grid,.bento,.proof").forEach(el => {
    el.classList.add("anim");
    vo.observe(el);
  });
} else {
  document.querySelectorAll(".chart,.timeline,.flow-grid,.bento,.proof,.bars").forEach(el => el.classList.add("in"));
}

// Segmented tab switchers with keyboard navigation and sliding indicator.
document.querySelectorAll(".tabs-wrap").forEach(wrap => {
  const list = wrap.querySelector('[role="tablist"]');
  if (!list || list.classList.contains("orb-tabs")) return;
  const tabs = [...list.querySelectorAll('[role="tab"]')];
  const panels = [...wrap.querySelectorAll('[role="tabpanel"]')];
  const select = (idx, focusTab = false) => {
    const i = ((idx % tabs.length) + tabs.length) % tabs.length;
    list.dataset.active = String(i);
    tabs.forEach((t, k) => {
      const on = k === i;
      t.setAttribute("aria-selected", String(on));
      t.tabIndex = on ? 0 : -1;
    });
    const targetId = tabs[i].getAttribute("aria-controls");
    panels.forEach(p => {
      const show = p.id === targetId;
      p.hidden = !show;
      if (show && !motion.matches) {
        p.querySelectorAll(".chart,.bars").forEach(v => {
          v.classList.remove("in");
          requestAnimationFrame(() => requestAnimationFrame(() => v.classList.add("in")));
        });
      }
    });
    if (focusTab) tabs[i].focus();
  };
  tabs.forEach((tab, i) => {
    tab.addEventListener("click", () => select(i, false));
    tab.addEventListener("keydown", e => {
      if (e.key === "ArrowRight") { e.preventDefault(); select(i + 1, true); }
      else if (e.key === "ArrowLeft") { e.preventDefault(); select(i - 1, true); }
      else if (e.key === "Home") { e.preventDefault(); select(0, true); }
      else if (e.key === "End") { e.preventDefault(); select(tabs.length - 1, true); }
    });
  });
});

const live = document.getElementById("live");
document.querySelectorAll(".copy").forEach(b => {
  let timer;
  b.addEventListener("click", () => {
    const code = b.previousElementSibling;
    const done = msg => {
      b.textContent = msg === "Copied" ? "Copied" : "Select and copy";
      if (live) live.textContent = msg;
      clearTimeout(timer);
      timer = setTimeout(() => { b.textContent = "Copy"; if (live) live.textContent = ""; }, 1600);
    };
    const fallback = () => {
      try {
        const r = document.createRange(); r.selectNodeContents(code);
        const s = getSelection(); s.removeAllRanges(); s.addRange(r);
      } catch {}
      done("Copy failed, text selected");
    };
    if (navigator.clipboard?.writeText) {
      navigator.clipboard.writeText(code.textContent).then(() => done("Copied"), fallback);
    } else {
      fallback();
    }
  });
});
