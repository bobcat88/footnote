// 3D perspective particle-wave field for the hero background ("data coming into focus").
// Draws only while the canvas is on screen, the tab is visible and reduced motion is off (then it paints one still frame).
export function initStream(c, motion) {
  const x = c.getContext("2d");
  let W = 0, H = 0, k = 1, cols = 0, rows = 0, count = 0;
  let ox = new Float32Array(0), oy = new Float32Array(0);
  let vx = new Float32Array(0), vy = new Float32Array(0);
  let raf = 0, lastT = 0, onScreen = true;
  let mx = 0, my = 0, pointerActive = false;

  function layout() {
    const nw = c.clientWidth, nh = c.clientHeight;
    const nk = Math.min(devicePixelRatio || 1, 2);
    if (!nw || !nh) return;
    if (nw === W && nh === H && nk === k && count > 0) {
      if (motion.matches) frame(0);
      return;
    }
    W = nw; H = nh; k = nk;
    c.width = Math.round(W * k);
    c.height = Math.round(H * k);

    const budget = Math.round(Math.min(1800, Math.max(360, (W * 1.15) / (k > 1.5 ? 1.15 : 1))));
    rows = W < 640 ? 18 : W < 1000 ? 22 : 28;
    cols = Math.max(18, Math.round(budget / rows));
    count = cols * rows;

    ox = new Float32Array(count);
    oy = new Float32Array(count);
    vx = new Float32Array(count);
    vy = new Float32Array(count);

    if (motion.matches) frame(0);
  }

  function frame(t) {
    raf = 0;
    if (!W || !H || !count) return;

    const reduce = motion.matches;
    const dt = reduce || !lastT ? 0.016 : Math.min(0.05, Math.max(0.001, (t - lastT) * 0.001));
    lastT = reduce ? 0 : t;
    const T = reduce ? 1.8 : t * 0.001;

    x.setTransform(k, 0, 0, k, 0, 0);
    x.clearRect(0, 0, W, H);
    x.fillStyle = "#5fd3c3";

    const narrow = W < 1000;
    const horizonY = narrow ? H * 0.44 : H * 0.34;
    const fov = 1.65;
    const zNear = 1.15;
    const zDepth = 3.45;
    const camY = 0.52;
    const amp = narrow ? 0.19 : 0.22;
    const spreadX = narrow ? 1.45 : 1.75;
    const scaleX = W * 0.56;
    const scaleY = H * 0.46;

    const radius = Math.min(180, W * 0.22);
    const radius2 = radius * radius;
    const stiffness = 120;
    const damping = Math.exp(-14 * dt);

    for (let r = 0; r < rows; r++) {
      const v = r / (rows - 1);
      const depth = 1 - v;
      const focus = depth * depth;
      const z = zNear + v * zDepth;
      const persp = fov / z;
      const baseSize = 0.95 + focus * 2.45;
      const baseAlpha = 0.05 + focus * 0.4;

      for (let col = 0; col < cols; col++) {
        const idx = r * cols + col;
        const u = (col / (cols - 1)) * 2 - 1;

        const w1 = Math.sin(u * 4.2 + T * 0.9 + v * 2.4);
        const w2 = Math.cos(v * 5.5 - T * 0.65 + u * 2.1) * 0.55;
        const w3 = Math.sin((u + v) * 6.8 + T * 0.45) * 0.25;
        const waveY = (w1 + w2 + w3) * amp;

        const sx = W * 0.5 + u * spreadX * persp * scaleX;
        const sy = horizonY + (camY - waveY) * persp * scaleY;

        let px = sx, py = sy, glowBoost = 0;

        if (!reduce) {
          let curOx = ox[idx], curOy = oy[idx];
          let curVx = vx[idx], curVy = vy[idx];

          if (pointerActive) {
            const dx = sx - mx;
            const dy = sy - my;
            const d2 = dx * dx + dy * dy;
            if (d2 < radius2 && d2 > 0.01) {
              const dist = Math.sqrt(d2);
              const f = 1 - dist / radius;
              const f2 = f * f;
              const push = f2 * 2600 * dt * (0.4 + depth * 0.6);
              curVx += (dx / dist) * push;
              curVy += (dy / dist) * push - f2 * 700 * dt;
              glowBoost = f * 0.16;
            }
          }

          curVx = (curVx - curOx * stiffness * dt) * damping;
          curVy = (curVy - curOy * stiffness * dt) * damping;
          curOx += curVx * dt;
          curOy += curVy * dt;

          ox[idx] = curOx;
          oy[idx] = curOy;
          vx[idx] = curVx;
          vy[idx] = curVy;
          px += curOx;
          py += curOy;
        }

        if (px < -8 || px > W + 8 || py < -8 || py > H + 8) continue;

        let alpha = baseAlpha + Math.max(0, w1) * 0.08 * depth + glowBoost;
        // Keep the upper-left hero typography zone calm for WCAG AA contrast.
        if (!narrow && px < W * 0.52 && py < H * 0.72) alpha *= 0.65;
        if (alpha > 0.58) alpha = 0.58;

        const size = baseSize + glowBoost * 2.2;
        const hs = size * 0.5;
        x.globalAlpha = alpha;
        x.fillRect(px - hs, py - hs, size, size);
      }
    }

    x.globalAlpha = 1;
    schedule();
  }

  function stop() {
    if (raf) {
      cancelAnimationFrame(raf);
      raf = 0;
    }
    lastT = 0;
  }

  function schedule() {
    if (!raf && onScreen && !document.hidden && !motion.matches) {
      raf = requestAnimationFrame(frame);
    }
  }

  function onPointerMove(e) {
    if (motion.matches || e.pointerType === "touch") return;
    const rect = c.getBoundingClientRect();
    const lx = e.clientX - rect.left;
    const ly = e.clientY - rect.top;
    if (lx >= 0 && lx <= rect.width && ly >= 0 && ly <= rect.height) {
      mx = lx;
      my = ly;
      pointerActive = true;
    } else {
      pointerActive = false;
    }
  }

  function onPointerLeave() {
    pointerActive = false;
  }

  new IntersectionObserver(([e]) => {
    onScreen = e.isIntersecting;
    if (onScreen) schedule();
    else stop();
  }).observe(c);

  document.addEventListener("visibilitychange", () => {
    if (document.hidden) stop();
    else schedule();
  });

  motion.addEventListener("change", () => {
    if (motion.matches) {
      stop();
      pointerActive = false;
      ox.fill(0); oy.fill(0); vx.fill(0); vy.fill(0);
      frame(0);
    } else {
      schedule();
    }
  });

  addEventListener("resize", layout, { passive: true });
  addEventListener("pointermove", onPointerMove, { passive: true });
  document.addEventListener("pointerleave", onPointerLeave, { passive: true });
  addEventListener("blur", onPointerLeave, { passive: true });

  layout();
  schedule();
}
