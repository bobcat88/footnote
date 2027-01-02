// Procedural 3D wireframe focus orb (2D-canvas perspective projection, zero dependencies).
// Palette locked to DESIGN.md: #09120b ground, #2b9185 accent, #5fd3c3 glow, #d7efe8 mint.
// Variants: default "hero" (cropped right, interactive cluster highlights) and "minimal" (calmer accent).
const BG = "#09120b", ACCENT = "43,145,133", GLOW = "95,211,195", MINT = "215,239,232";
const CLUSTER_KEYS = ["library", "memory", "code", "lean"];
const CLUSTER_META = {
  // Spherical centers [lat, lon] arranged on the front-left hemisphere so each highlights clearly.
  library: { lat: 0.42, lon: -0.58, shape: "grid" },
  memory:  { lat: 0.16, lon:  0.14, shape: "web" },
  code:    { lat: -0.44, lon: -0.52, shape: "graph" },
  lean:    { lat: -0.10, lon:  0.66, shape: "ring" },
};
const rgba = (rgb, a) => `rgba(${rgb},${a <= 0 ? 0 : a >= 1 ? 1 : a.toFixed(3)})`;
const clamp = (v, lo, hi) => (v < lo ? lo : v > hi ? hi : v);

function seeded(s) {
  return () => {
    s = (s + 0x6d2b79f5) | 0;
    let t = Math.imul(s ^ (s >>> 15), 1 | s);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

function sphToCart(lat, lon, r = 1) {
  const cl = Math.cos(lat);
  return [cl * Math.sin(lon) * r, -Math.sin(lat) * r, cl * Math.cos(lon) * r];
}

function buildGeometry(minimal) {
  const rnd = seeded(minimal ? 29 : 17);
  const latRings = minimal ? [-0.95, -0.45, 0, 0.45, 0.95] : [-1.1, -0.72, -0.35, 0, 0.35, 0.72, 1.1];
  const lonCount = minimal ? 8 : 12;
  const segs = minimal ? 32 : 44;

  // Precompute wireframe rings (latitude parallels, longitude meridians, two orbital focus rings).
  const rings = [];
  for (const lat of latRings) {
    const pts = [];
    for (let i = 0; i <= segs; i++) pts.push(sphToCart(lat, (i / segs) * Math.PI * 2, 1));
    rings.push({ pts, kind: lat === 0 ? "eq" : "lat" });
  }
  for (let m = 0; m < lonCount; m++) {
    const lon = (m / lonCount) * Math.PI;
    const pts = [];
    for (let i = 0; i <= segs; i++) {
      const a = (i / segs) * Math.PI * 2;
      pts.push([Math.cos(a) * Math.sin(lon), Math.sin(a), Math.cos(a) * Math.cos(lon)]);
    }
    rings.push({ pts, kind: "lon" });
  }
  if (!minimal) {
    for (const [tiltX, tiltZ, rad] of [[0.46, 0.32, 1.14], [-0.52, -0.24, 1.07]]) {
      const pts = [], cx = Math.cos(tiltX), sx = Math.sin(tiltX), cz = Math.cos(tiltZ), sz = Math.sin(tiltZ);
      for (let i = 0; i <= segs + 8; i++) {
        const a = (i / (segs + 8)) * Math.PI * 2;
        const x0 = Math.cos(a) * rad, z0 = Math.sin(a) * rad;
        const y1 = -z0 * sx, z1 = z0 * cx;
        pts.push([x0 * cz - y1 * sz, x0 * sz + y1 * cz, z1]);
      }
      rings.push({ pts, kind: "orbit" });
    }
  }

  // Build four product node clusters inside the sphere volume.
  const clusters = {};
  const per = minimal ? 6 : 12;
  for (const key of CLUSTER_KEYS) {
    const meta = CLUSTER_META[key];
    const [bx, by, bz] = sphToCart(meta.lat, meta.lon, 0.62);
    const nodes = [], edges = [];
    for (let i = 0; i < per; i++) {
      let lx, ly, lz;
      if (meta.shape === "grid") {
        lx = ((i % 4) - 1.5) * 0.14;
        ly = (Math.floor(i / 4) - 1) * 0.15;
        lz = (rnd() - 0.5) * 0.18;
      } else if (meta.shape === "ring") {
        const a = (i / per) * Math.PI * 2;
        const rr = i % 3 === 0 ? 0.15 : 0.27;
        lx = Math.cos(a) * rr; ly = Math.sin(a) * rr * 0.72; lz = Math.sin(a * 2) * 0.10;
      } else if (meta.shape === "graph") {
        const col = i < 3 ? -0.22 : i < 7 ? 0 : 0.22;
        const row = i < 3 ? i - 1 : i < 7 ? (i - 4.5) * 0.9 : (i - 9) * 0.8;
        lx = col; ly = row * 0.17; lz = (rnd() - 0.5) * 0.20;
      } else {
        const a = i * 2.399963 + rnd() * 0.2;
        const rr = 0.08 + Math.sqrt((i + 0.5) / per) * 0.24;
        lx = Math.cos(a) * rr; ly = Math.sin(a) * rr; lz = (rnd() - 0.5) * 0.28;
      }
      nodes.push([bx + lx, by + ly, bz + lz, i % 4 === 0 ? 1.35 : 1.0, rnd() * 6.28]);
    }
    if (meta.shape === "graph") {
      for (let i = 0; i < Math.min(3, per); i++) for (let j = 3; j < Math.min(7, per); j++) if ((i + j) % 2 === 0) edges.push([i, j]);
      for (let i = 3; i < Math.min(7, per); i++) for (let j = 7; j < per; j++) if ((i + j) % 2 === 1) edges.push([i, j]);
    } else if (meta.shape === "ring") {
      for (let i = 0; i < per; i++) edges.push([i, (i + 1) % per]);
      for (let i = 0; i < per; i += 3) edges.push([i, (i + 6) % per]);
    } else {
      for (let i = 0; i < per; i++) {
        let b1 = -1, b2 = -1, d1 = 9, d2 = 9;
        for (let j = 0; j < per; j++) {
          if (i === j) continue;
          const dx = nodes[i][0] - nodes[j][0], dy = nodes[i][1] - nodes[j][1], dz = nodes[i][2] - nodes[j][2];
          const d = dx * dx + dy * dy + dz * dz;
          if (d < d1) { d2 = d1; b2 = b1; d1 = d; b1 = j; } else if (d < d2) { d2 = d; b2 = j; }
        }
        if (b1 > i) edges.push([i, b1]);
        if (b2 > i && !minimal) edges.push([i, b2]);
      }
    }
    clusters[key] = { nodes, edges, center: [bx, by, bz] };
  }

  // Subtle ambient starfield dust anchored on the outer shell.
  const dust = Array.from({ length: minimal ? 22 : 52 }, () => {
    const u = rnd() * 2 - 1, lon = rnd() * Math.PI * 2, lat = Math.asin(u);
    return sphToCart(lat, lon, 0.88 + rnd() * 0.22);
  });

  return { rings, clusters, dust };
}

export function initStream(c, motion) {
  const x = c.getContext("2d");
  if (!x) return { setCluster() {} };

  const minimal = c.dataset.orb === "minimal";
  const geo = buildGeometry(minimal);
  const weights = { library: 1, memory: 0, code: 0, lean: 0 };
  let targetCluster = CLUSTER_KEYS.includes(c.dataset.cluster) ? c.dataset.cluster : (minimal ? "none" : "library");
  for (const k of CLUSTER_KEYS) weights[k] = k === targetCluster ? 1 : 0;

  let W = 0, H = 0, dpr = 1, raf = 0, lastT = 0, onScreen = true;
  let yaw = -0.35, pitch = 0.22, aimYaw = 0, aimPitch = 0, ptrX = 0, ptrY = 0;

  function setCluster(name) {
    const next = CLUSTER_KEYS.includes(name) ? name : "none";
    targetCluster = next;
    c.dataset.cluster = next;
    if (next !== "none") {
      const m = CLUSTER_META[next];
      aimYaw = -m.lon * 0.55;
      aimPitch = m.lat * 0.42;
    } else {
      aimYaw = 0; aimPitch = 0;
    }
    if (motion.matches) {
      for (const k of CLUSTER_KEYS) weights[k] = k === next ? 1 : 0;
      frame(0);
    } else {
      schedule();
    }
  }

  function layout() {
    const nw = c.clientWidth, nh = c.clientHeight, nk = Math.min(devicePixelRatio || 1, 2);
    if (!nw || !nh) return;
    if (nw === W && nh === H && nk === dpr) {
      if (motion.matches) frame(0);
      return;
    }
    W = nw; H = nh; dpr = nk;
    c.width = Math.round(W * dpr);
    c.height = Math.round(H * dpr);
    if (motion.matches) frame(0);
  }

  function project(pt, cy0, cy1, cp0, cp1, cx, cy, R) {
    const x1 = pt[0] * cy0 + pt[2] * cy1;
    const z1 = -pt[0] * cy1 + pt[2] * cy0;
    const y2 = pt[1] * cp0 - z1 * cp1;
    const z2 = pt[1] * cp1 + z1 * cp0;
    const fov = 3.0;
    const s = fov / (fov - z2);
    return [cx + x1 * R * s, cy + y2 * R * s, z2, s];
  }

  function frame(t) {
    raf = 0;
    if (!W || !H) return;
    const reduce = motion.matches;
    const dt = reduce || !lastT ? 0.016 : Math.min(0.05, Math.max(0.001, (t - lastT) * 0.001));
    lastT = reduce ? 0 : t;
    const T = reduce ? 0.85 : t * 0.001;

    // Smoothly blend cluster emphasis (~280 ms settle) and gentle rotation.
    const lerpW = reduce ? 1 : 1 - Math.exp(-10 * dt);
    for (const k of CLUSTER_KEYS) {
      const goal = k === targetCluster ? 1 : 0;
      weights[k] += (goal - weights[k]) * lerpW;
    }
    const baseYaw = minimal ? T * 0.06 - 0.3 : T * 0.14 - 0.35 + aimYaw + ptrX * 0.18;
    const basePitch = minimal ? 0.18 : 0.20 + Math.sin(T * 0.22) * 0.06 + aimPitch + ptrY * 0.14;
    if (reduce) { yaw = baseYaw; pitch = basePitch; }
    else { yaw += (baseYaw - yaw) * (1 - Math.exp(-4.5 * dt)); pitch += (basePitch - pitch) * (1 - Math.exp(-4.5 * dt)); }

    const narrow = W < 820;
    const R = minimal
      ? Math.min(W * 0.34, H * 0.66)
      : narrow ? Math.min(W * 0.41, H * 0.22) : Math.min(W * 0.29, H * 0.58);
    const cx = minimal
      ? W * 0.88
      : narrow ? W * 0.50 : Math.min(W * 0.85, W * 0.50 + 570);
    const cy = minimal
      ? H * 0.52
      : narrow ? H * 0.84 : H * 0.50;

    const cy0 = Math.cos(yaw), cy1 = Math.sin(yaw);
    const cp0 = Math.cos(pitch), cp1 = Math.sin(pitch);

    x.setTransform(dpr, 0, 0, dpr, 0, 0);
    x.clearRect(0, 0, W, H);

    // Subtle internal radial focus halo (no CSS backdrop-filter blur).
    const g = x.createRadialGradient(cx - R * 0.22, cy - R * 0.24, R * 0.08, cx, cy, R * 1.26);
    g.addColorStop(0, rgba(GLOW, minimal ? 0.09 : 0.16));
    g.addColorStop(0.48, rgba(ACCENT, minimal ? 0.05 : 0.10));
    g.addColorStop(0.78, rgba(ACCENT, 0.02));
    g.addColorStop(1, "rgba(9,18,11,0)");
    x.fillStyle = g;
    x.beginPath();
    x.arc(cx, cy, R * 1.26, 0, Math.PI * 2);
    x.fill();

    // Outer glass rim outline.
    x.lineWidth = minimal ? 1 : 1.2;
    x.strokeStyle = rgba(GLOW, minimal ? 0.20 : 0.32);
    x.beginPath();
    x.arc(cx, cy, R * 1.005, 0, Math.PI * 2);
    x.stroke();

    // Subtle clipped inner darkening disc for depth separation over #09120b.
    x.fillStyle = rgba("9,18,11", 0.32);
    x.beginPath();
    x.arc(cx, cy, R, 0, Math.PI * 2);
    x.fill();

    // Wireframe latitude, longitude, and orbital rings.
    const alphaScale = minimal ? 0.56 : 1;
    for (const ring of geo.rings) {
      const pts = ring.pts;
      let prev = project(pts[0], cy0, cy1, cp0, cp1, cx, cy, R);
      for (let i = 1; i < pts.length; i++) {
        const cur = project(pts[i], cy0, cy1, cp0, cp1, cx, cy, R);
        const zAvg = (prev[2] + cur[2]) * 0.5;
        const depth = clamp((zAvg + 1.1) / 2.2, 0, 1);
        const isFront = zAvg >= 0;
        let a, lw, col;
        if (ring.kind === "orbit") {
          a = (0.08 + depth * 0.28) * alphaScale;
          lw = isFront ? 1.05 : 0.6;
          col = isFront ? GLOW : ACCENT;
        } else if (ring.kind === "eq") {
          a = (0.10 + depth * 0.34) * alphaScale;
          lw = isFront ? 1.15 : 0.65;
          col = isFront ? GLOW : ACCENT;
        } else {
          a = (0.04 + depth * 0.16) * alphaScale;
          lw = isFront ? 0.85 : 0.5;
          col = ACCENT;
        }
        x.strokeStyle = rgba(col, a);
        x.lineWidth = lw;
        x.beginPath();
        x.moveTo(prev[0], prev[1]);
        x.lineTo(cur[0], cur[1]);
        x.stroke();
        prev = cur;
      }
    }

    // Outer ambient dust points.
    x.fillStyle = rgba(GLOW, minimal ? 0.18 : 0.30);
    for (const d of geo.dust) {
      const p = project(d, cy0, cy1, cp0, cp1, cx, cy, R);
      const sz = 1 + clamp((p[2] + 1) * 0.5, 0, 1) * 1.1;
      x.globalAlpha = (0.10 + clamp((p[2] + 1) * 0.5, 0, 1) * 0.38) * alphaScale;
      x.fillRect(p[0] - sz * 0.5, p[1] - sz * 0.5, sz, sz);
    }
    x.globalAlpha = 1;

    // Product node clusters inside the orb.
    for (const key of CLUSTER_KEYS) {
      const cl = geo.clusters[key];
      const w = minimal ? 0.22 : weights[key];
      const base = minimal ? 0.24 : 0.20 + w * 0.80;
      const projNodes = cl.nodes.map(n => {
        const pulse = reduce ? 0 : Math.sin(T * 1.3 + n[4]) * 0.012;
        return [project([n[0] + pulse, n[1] - pulse * 0.5, n[2]], cy0, cy1, cp0, cp1, cx, cy, R), n[3]];
      });

      // Edges between nodes in the cluster.
      x.lineWidth = minimal ? 0.7 : 0.75 + w * 0.7;
      for (const [i, j] of cl.edges) {
        const a = projNodes[i][0], b = projNodes[j][0];
        const depth = clamp(((a[2] + b[2]) * 0.5 + 1) * 0.5, 0, 1);
        x.strokeStyle = rgba(w > 0.35 ? GLOW : ACCENT, (0.06 + depth * 0.36) * base * (minimal ? 0.75 : 1));
        x.beginPath();
        x.moveTo(a[0], a[1]);
        x.lineTo(b[0], b[1]);
        x.stroke();
      }

      // Highlight ring around active cluster centroid.
      if (!minimal && w > 0.12) {
        const ctr = project(cl.center, cy0, cy1, cp0, cp1, cx, cy, R);
        const haloR = R * (0.28 + (1 - w) * 0.05);
        const hg = x.createRadialGradient(ctr[0], ctr[1], 2, ctr[0], ctr[1], haloR);
        hg.addColorStop(0, rgba(MINT, 0.16 * w));
        hg.addColorStop(0.5, rgba(GLOW, 0.08 * w));
        hg.addColorStop(1, "rgba(9,18,11,0)");
        x.fillStyle = hg;
        x.beginPath();
        x.arc(ctr[0], ctr[1], haloR, 0, Math.PI * 2);
        x.fill();
      }

      // Nodes.
      for (const [p, szMul] of projNodes) {
        const depth = clamp((p[2] + 1) * 0.5, 0, 1);
        const r = (1.35 + depth * 1.65 + w * 1.35) * szMul * (minimal ? 0.78 : 1);
        if (!minimal && w > 0.3) {
          x.fillStyle = rgba(GLOW, (0.12 + depth * 0.18) * w);
          x.beginPath();
          x.arc(p[0], p[1], r * 2.2, 0, Math.PI * 2);
          x.fill();
        }
        x.fillStyle = rgba(w > 0.45 ? MINT : GLOW, (0.20 + depth * 0.65) * base);
        x.beginPath();
        x.arc(p[0], p[1], r, 0, Math.PI * 2);
        x.fill();
      }
    }

    // Specular rim arc on the upper-left curve (matches lens motif).
    x.strokeStyle = rgba(MINT, minimal ? 0.18 : 0.34);
    x.lineWidth = minimal ? 1 : 1.4;
    x.beginPath();
    x.arc(cx, cy, R - 1, Math.PI * 1.06, Math.PI * 1.54);
    x.stroke();

    // Subtle ground mask so left hero typography keeps crisp contrast and bottom edge melts into #09120b.
    if (!minimal && !narrow) {
      const fade = x.createLinearGradient(0, 0, W * 0.56, 0);
      fade.addColorStop(0, BG);
      fade.addColorStop(0.58, "rgba(9,18,11,0.55)");
      fade.addColorStop(1, "rgba(9,18,11,0)");
      x.fillStyle = fade;
      x.fillRect(0, 0, W * 0.56, H);
    }
    const bFade = x.createLinearGradient(0, H * 0.78, 0, H);
    bFade.addColorStop(0, "rgba(9,18,11,0)");
    bFade.addColorStop(1, BG);
    x.fillStyle = bFade;
    x.fillRect(0, H * 0.78, W, H * 0.22);

    schedule();
  }

  function stop() {
    if (raf) { cancelAnimationFrame(raf); raf = 0; }
    lastT = 0;
  }

  function schedule() {
    if (!raf && onScreen && !document.hidden && !motion.matches) raf = requestAnimationFrame(frame);
  }

  function onPointerMove(e) {
    if (minimal || motion.matches || e.pointerType === "touch") return;
    const rect = c.getBoundingClientRect();
    if (!rect.width || !rect.height) return;
    ptrX = clamp(((e.clientX - rect.left) / rect.width - 0.5) * 2, -1, 1);
    ptrY = clamp(((e.clientY - rect.top) / rect.height - 0.5) * 2, -1, 1);
  }

  new IntersectionObserver(([e]) => {
    onScreen = e.isIntersecting;
    if (onScreen) schedule();
    else stop();
  }).observe(c);

  document.addEventListener("visibilitychange", () => (document.hidden ? stop() : schedule()));
  motion.addEventListener("change", () => {
    if (motion.matches) {
      stop();
      ptrX = 0; ptrY = 0;
      for (const k of CLUSTER_KEYS) weights[k] = k === targetCluster ? 1 : 0;
      frame(0);
    } else {
      schedule();
    }
  });
  addEventListener("resize", layout, { passive: true });
  if (!minimal) {
    addEventListener("pointermove", onPointerMove, { passive: true });
    document.addEventListener("pointerleave", () => { ptrX = 0; ptrY = 0; }, { passive: true });
  }

  layout();
  schedule();
  return { setCluster };
}
