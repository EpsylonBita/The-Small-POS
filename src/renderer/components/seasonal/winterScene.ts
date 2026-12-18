import { collectSurfaces, drawBanks, rimAt, type Deck } from './snowbanks';
type Ctx = CanvasRenderingContext2D;
type Light = { x: number; y: number; ang: number; color: string; s: number; k: number };
interface Particle {
  x: number;
  y: number;
  vx: number;
  vy: number;
  r: number;
  age: number;
  gold: boolean;
  g: number;
  life: number;
}
interface Spark {
  x: number;
  y: number;
  vx: number;
  vy: number;
  r: number;
  a: number;
  star: boolean;
}
const tau = 2 * Math.PI,
  rand = Math.random,
  clamp = (v: number, a: number, b: number) => Math.min(b, Math.max(a, v));

/** One animation clock per signed-in window. The stage never dispatches a business action. */
export function mountWinter(sky: HTMLElement, front: HTMLElement) {
  const host = sky.parentElement;
  if (!host || !window.matchMedia || !window.requestAnimationFrame) return;
  const motion = window.matchMedia('(prefers-reduced-motion: reduce)');
  const contrast = window.matchMedia('(forced-colors: active)');
  let playing = !motion.matches;
  let followUntil = 0;
  const el = (id: string) =>
    (sky.querySelector('[data-winter-fx="' + id + '"]') ||
      front.querySelector('[data-winter-fx="' + id + '"]')) as HTMLElement;
  const aurora = el('aurora'),
    town = el('village'),
    sleigh = el('sleigh'),
    moon = el('luna');
  const layers = new Map<string, Ctx>();
  for (const c of [...sky.querySelectorAll('canvas'), ...front.querySelectorAll('canvas')]) {
    const ctx = c.getContext('2d');
    if (!ctx) return;
    layers.set(c.dataset.winterFx!, ctx);
  }
  let W = 0,
    H = 0,
    D = 1,
    seed = 719,
    floorY = 0,
    topY = 0,
    skyY = 0,
    santaWidth = 0,
    elapsed = 0,
    last = 0,
    flight = 0,
    prevX = -600,
    frame = 0,
    day = sky.dataset.day === 'true';
  // Local coordinates begin below the window frame.
  const T = 0,
    flightTime = 13.5;
  let bounds = sky.getBoundingClientRect(),
    decks: Deck[] = [],
    lights: Light[] = [],
    particles: Particle[] = [],
    flakes: ReturnType<typeof makeFlake>[] = [];
  let fc: Ctx,
    tc: Ctx,
    lc: Ctx,
    banks: Ctx,
    dirty = true,
    resize = true,
    disposed = false,
    showFlight = false;
  const mouse = { x: -500, y: -500, vx: 0, vy: 0, dx: 0, dy: 0 };
  const rnd = () => (seed = (Math.imul(1664525, seed) + 1013904223) >>> 0) / 4294967296;
  const canvas = (id: string, h = H) => {
    const ctx = layers.get(id)!,
      f = ctx.canvas;
    f.width = Math.ceil(W * D);
    f.height = Math.ceil(h * D);
    f.style.width = W + 'px';
    f.style.height = h + 'px';
    ctx.scale(D, D);
    return ctx;
  };
  function dot(c: Ctx, x: number, y: number, r: number, fill: string | CanvasGradient) {
    c.fillStyle = fill;
    c.beginPath();
    c.arc(x, y, r, 0, tau);
    c.fill();
  }
  function line(c: Ctx, x: number, y: number, a: number, b: number, s: string, w = 1) {
    c.beginPath();
    c.moveTo(x, y);
    c.lineTo(a, b);
    c.strokeStyle = s;
    c.lineWidth = w;
    c.stroke();
  }
  function glow(c: Ctx, x: number, y: number, r: number, col: string) {
    const g = c.createRadialGradient(x, y, 0, x, y, r);
    g.addColorStop(0, col);
    g.addColorStop(1, col.slice(0, 7) + '00');
    dot(c, x, y, r, g);
  }
  function sparkle(c: Ctx, x: number, y: number, r: number, color: string) {
    c.fillStyle = color;
    c.beginPath();
    for (let i = 0; i < 8; i++) {
      const a = (i * Math.PI) / 4,
        s = i % 2 ? 0.18 : 1;
      c.lineTo(x + Math.cos(a) * r * 0.73 * s, y + Math.sin(a) * r * s);
    }
    c.fill();
  }
  function backdrop() {
    seed = 1809;
    const s = canvas('stars'),
      m = canvas('ridge');
    for (let i = 0; i < Math.round((W * H) / 1820); i++) {
      const x = rnd() * W,
        y = rnd() * H * 0.845,
        r = 0.25 + 1.12 * rnd() ** 4;
      s.globalAlpha = 0.22 + rnd() * 0.69;
      if (rnd() < 0.052) {
        glow(s, x, y, 11, '#87dfff88');
        sparkle(s, x, y, 2 + rnd() * 4, '#eefbff');
      } else dot(s, x, y, r, '#ccecff');
    }

    const heights = [0.24, 0.15, 0.088],
      palette = day ? ['#9ab5d4', '#688fb3', '#47749c'] : ['#34587b', '#1e3e61', '#102a49'];
    for (let j = 0; j < 3; j++) {
      const pts: [number, number][] = [],
        n = 165,
        dy = H * heights[j];
      for (let i = 0; i <= n; i++) {
        const q = i / n;
        const y =
          H * 0.92 -
          dy *
            (0.45 +
              0.25 * Math.sin(q * 17 + j * 2.1) +
              0.2 * Math.cos(q * 36 + j * 1.2) +
              0.059 * Math.cos(q * 81 + j) +
              0.09 * rnd());
        pts.push([W * q, y]);
      }
      const g = m.createLinearGradient(0, H * 0.65, 0, H * 0.96);
      g.addColorStop(0, palette[j]);
      g.addColorStop(1, day ? '#cfdfed' : '#527b9c');
      m.beginPath();
      m.moveTo(0, H);
      for (let p of pts) m.lineTo(...p);
      m.lineTo(W, H);
      m.fillStyle = g;
      m.fill();
      if (!j) {
        for (let i = 0; i < n; i++) {
          let [x, y] = pts[i],
            [x1, y1] = pts[i + 1];
          if (y1 > y - 3) {
            m.fillStyle = '#c8ecff30';
            m.beginPath();
            m.moveTo(x, y);
            m.lineTo(x1, y1);
            m.lineTo(x - 16 * rnd(), y + dy * (0.06 + 0.14 * rnd()));
            m.fill();
          }
        }
      }
      if (j) {
        for (let i = 0; i < n; i++) {
          let [x, y] = pts[i];
          for (let k = 0; k < 4; k++) {
            let px = x + (W / n) * rnd(),
              r = 2 + rnd() * (j === 2 ? 19 : 9);
            m.fillStyle = palette[j];
            m.beginPath();
            m.moveTo(px - r * 0.3, y + 7);
            m.lineTo(px, y - r);
            m.lineTo(px + r * 0.28, y + 9);
            m.fill();
          }
        }
      }
    }
  }
  function branch(c: Ctx, x: number, y: number, dir: number, len: number, sub = false) {
    const dx = Math.cos(dir),
      dy = Math.sin(dir);
    line(c, x, y, x + dx * len, y + dy * len, '#243e32', sub ? 1.7 : 4.7);
    for (let i = 0; i < len; i += sub ? 1.9 : 5) {
      for (let side of [-1, 1]) {
        let a = dir + side * (0.32 + rnd() * 0.62),
          l = (sub ? 9 : 22) * (1.1 - (0.53 * i) / len) * (0.77 + rnd() * 0.51);
        let xx = x + dx * i,
          yy = y + dy * i;
        if (!sub && rnd() < 0.53) {
          branch(c, xx, yy, a, l * 1.6, true);
          continue;
        }
        let col = ['#1a574f', '#0b382f', '#286354', '#36836c', '#0b2926', '#59977c'][Math.floor(rnd() * 6)];
        const ex = xx + l * Math.cos(a),
          ey = yy + l * Math.sin(a);
        line(c, xx, yy, ex, ey, col, 0.7 + rnd() * 0.98);
        if (rnd() < 0.12) line(c, ex, ey, ex - 3, ey + 1, '#ddf5fcb0', 1.1);
      }
    }
  }
  function ornament(c: Ctx, x: number, y: number, r: number, color: string[]) {
    line(c, x, T, x, y, '#e4d580aa', 0.9);
    c.fillStyle = '#f0da78';
    c.fillRect(x - r * 0.25, y - r * 1.21, r * 0.5, r * 0.31);
    const g = c.createRadialGradient(x - r * 0.4, y - r * 0.51, 0.2, x, y, r);
    g.addColorStop(0, '#fffcdf');
    g.addColorStop(0.18, color[0]);
    g.addColorStop(0.61, color[1]);
    g.addColorStop(0.92, color[2]);
    g.addColorStop(1, color[0]);
    dot(c, x, y, r, g);
    for (let i = 0; i < 9; i++) {
      const a = i * 2.5;
      dot(c, x + Math.cos(a) * r * 0.74, y + Math.sin(a) * r * 0.25, r * 0.047, '#fff7d396');
    }
    sparkle(c, x + r * 0.15, y - r * 0.15, r * 0.36, '#ffefc1ca');
  }
  function greenery() {
    seed = 870;
    lights = [];
    const c = canvas('fir', Math.min(H, 248));
    lc = canvas('lit', Math.min(H, 248));
    c.lineCap = 'round';
    const n = W > 960 ? 5 : 3,
      p = W / n,
      swag = W < 781 ? 21 : clamp(topY - T - 14, 23, 49);
    const wire = (x: number) => T + 1 + swag * (1 - (((x % p) / p) * 2 - 1) ** 2) + 2 * Math.cos(0.025 * x);
    for (let i = 0; i < W; i += 2) line(c, i, wire(i), i + 2, wire(i + 2), '#101827', 2.1);
    for (let i = 0; i < W; i += 2) line(c, i, wire(i) - 0.6, i + 2, wire(i + 2) - 0.6, '#c0b06959', 0.6);
    for (let k = 0; k <= n; k++) {
      let x = k * p;
      for (let s of [-1, 1]) {
        branch(c, x, T - 4, s === 1 ? 0.25 : Math.PI - 0.25, 35 + rnd() * 34);
        branch(c, x, T - 6, s === 1 ? 0.44 : Math.PI - 0.44, 26 + rnd() * 14);
      }
    }
    const red = ['#ff7864', '#cd1738', '#570f28'],
      gold = ['#fff1ac', '#ebca37', '#6f2230'];
    for (let side of [0, 1]) {
      c.save();
      if (side) {
        c.translate(W, 0);
        c.scale(-1, 1);
      }
      const sc = W < 781 ? 0.48 : clamp(W / 1350, 0.82, 1.32);
      c.translate(0, T);
      c.scale(sc, sc);
      c.translate(0, -T);
      for (let i = 0; i < 11; i++) branch(c, -7, T - 2, i * 0.163, 55 + rnd() * 65);
      for (let i = 0; i < 3; i++) branch(c, -2, T + 53 + i * 18, 1.23 + rnd() * 0.34, 52 + rnd() * 35);
      ornament(c, 89, T + 65, 10, side ? red : gold);
      ornament(c, 59, T + 42, 13, side ? gold : red);
      ornament(c, 119, T + 41, 6, red);
      c.restore();
    }
    const palette = ['#ff4855', '#ffd967', '#55edc5', '#76bbff', '#ff6685', '#ffdf4b', '#8cf3bc', '#ffe67b'];
    const count = Math.ceil(W / 31);
    for (let i = 0; i < count; i++) {
      const x = (W * (i + 0.5)) / count,
        y = wire(x),
        ang = (rnd() - 0.5) * 0.85;
      lights.push({ x, y, ang, color: palette[i % palette.length], s: 0.83 + rnd() * 0.26, k: rnd() * tau });
    }
    for (let side of [0, W])
      for (let i = 0; i < 5; i++)
        lights.push({
          x: side + (side ? -1 : 1) * (7 + 8 * rnd()),
          y: T + 49 + i * 29,
          ang: (rnd() - 0.5) * 0.8,
          color: palette[(i + (side ? 1 : 4)) % 8],
          s: 0.78,
          k: rnd() * tau,
        });
  }
  function illuminate(t: number) {
    const c = lc;
    c.clearRect(0, 0, W, 248);
    for (let v of lights) {
      const distance = Math.hypot(mouse.x - v.x, mouse.y - v.y);
      const energy = Math.max(0, 1 - distance / 142),
        w = 0.71 + 0.19 * Math.sin(t * 2.2 + v.k) + 0.1 * Math.cos(t * 1.8 + v.x * 0.018);
      // Lights switch on from the ornament side, one after another.
      const on = clamp((t - 1.02 - 0.73 * (1 - v.x / W)) * 6, 0, 1);
      if (!on) continue;
      c.save();
      c.globalAlpha = on;
      c.translate(v.x, v.y);
      c.rotate(v.ang + 0.11 * Math.sin(v.k + t * 1.5) + energy * 0.6 * Math.sin(5 * t + v.k));
      c.scale(v.s, v.s);
      c.fillStyle = '#142f29';
      c.fillRect(-2.5, -1, 5, 7);
      line(c, -2, 3, 2, 3, '#b0ae74', 0.7);
      c.translate(0, 10);
      c.globalAlpha = w * on;
      {
        glow(c, 0, 0, 20 + energy * 16, v.color + '66');
        glow(c, 0, 0, 9 + energy * 11, v.color + 'a8');
      }
      c.fillStyle = v.color;
      c.beginPath();
      c.ellipse(0, 0, 3.5, 5.65, 0, 0, tau);
      c.fill();
      {
        c.globalAlpha = (0.4 + w * 0.55) * on;
        c.fillStyle = '#fffcd7';
        c.beginPath();
        c.ellipse(-0.43, -0.6, 1.65, 3.23, 0, 0, tau);
        c.fill();
        if (energy > 0.34) sparkle(c, 0, 0, 7 + 4 * energy, '#ffffe7');
      }
      c.restore();
    }
  }
  function measure() {
    dirty = false;
    bounds = sky.getBoundingClientRect();
    decks = collectSurfaces(host!, bounds);
    floorY = town.getBoundingClientRect().top - bounds.top;
    const rows = decks.filter((d) => d.kind === 'row');
    const strip = decks.find((d) => d.kind === 'tabs');
    const bottom = Math.max(strip?.bottom ?? 0, ...rows.map((d) => d.bottom));
    const grid = host!.querySelector('.order-grid-stage');
    const mascot = grid?.querySelector('[data-orders-empty] .orders-pip');
    const obstacle = mascot ? mascot.getBoundingClientRect().top - bounds.top : floorY;
    const room = Math.min(floorY, obstacle) - bottom;
    // A full order list or a non-order workspace takes priority over the sleigh.
    showFlight = !!strip && room > 100 && !!grid && (rows.length > 0 || !!mascot);
    santaWidth = Math.min(W * 0.44, Math.max(160, room * 1.78), 420);
    skyY = bottom + room * 0.53;
    sleigh.style.width = santaWidth + 'px';
    sleigh.style.opacity = showFlight ? '1' : '0';
    moon.style.top = (showFlight ? skyY - 12 : Math.max(topY + 72, floorY - 90)) + 'px';
    moon.style.visibility = showFlight ? 'visible' : 'hidden';
    if (!showFlight) {
      tc.clearRect(0, 0, W, H);
      comet.length = 0;
    }
  }
  function makeFlake(start: boolean) {
    const z = 0.16 + 0.84 * rand() ** 2;
    return {
      x: rand() * W,
      y: start ? rand() * H : -8,
      z,
      phase: rand() * tau,
      vx: 0,
      vy: 0,
      star: rand() < 0.035,
    };
  }
  function spray(x: number, y: number, count = 9, speed = 75, gold = false) {
    if (!playing) return;
    for (let i = 0; i < count && particles.length < 220; i++) {
      const a = rand() * tau,
        p = speed * (0.24 + rand() * 0.9);
      particles.push({
        x,
        y,
        gold,
        vx: Math.cos(a) * p,
        vy: Math.sin(a) * p - 35,
        g: gold ? 28 : 195,
        life: 0.36 + rand() * 0.62,
        age: 0,
        r: rand() * (gold ? 3.2 : 2.4) + 0.62,
      });
    }
  }

  function pointer(e: PointerEvent) {
    if (!playing || document.hidden || contrast.matches) return;
    const x = e.clientX - bounds.left,
      y = e.clientY - bounds.top;
    if (y < 0 || y > H) return;
    const dx = mouse.x < 0 ? 0 : x - mouse.x,
      dy = mouse.y < 0 ? 0 : y - mouse.y;
    Object.assign(mouse, {
      x,
      y,
      vx: clamp(mouse.vx * 0.4 + dx * 15, -520, 520),
      vy: clamp(mouse.vy * 0.4 + dy * 15, -520, 520),
    });
    for (const d of decks) {
      if (x < d.left || x > d.right || Math.abs(y - rimAt(d, x)) > 11 || elapsed - d.last < 0.12) continue;
      d.last = elapsed;
      spray(x, rimAt(d, x), 10, 68);
    }
    if (e.type === 'pointerdown') {
      const hit = decks.find((d) => x >= d.left && x <= d.right && y >= d.top && y <= d.bottom);
      if (hit) spray(x, rimAt(hit, x), 19, 96);
      else if (showFlight && y > skyY - santaWidth * 0.3 && y < floorY) spray(x, y, 22, 98, true);
    }
  }
  function snowField(dt: number, t: number) {
    const c = fc;
    c.clearRect(0, 0, W, H);
    c.save();
    c.beginPath();
    c.rect(0, T, W, H - T);
    c.clip();
    const m = mouse;
    m.vx *= Math.exp(-8 * dt);
    m.vy *= Math.exp(-8 * dt);
    const n = flakes.length;
    for (let i = 0; i < n; i++) {
      const f = flakes[i],
        dx = f.x - m.x,
        dy = f.y - m.y,
        r2 = dx * dx + dy * dy;
      if (r2 < 22000) {
        const k = dt * (1 - r2 / 22000) ** 2 * (0.55 + f.z);
        f.vx += k * (dx * 4 - dy * 4 + m.vx * 4.1);
        f.vy += k * (dy * 5 + dx * 4 + m.vy * 3.4);
      }
      f.vx *= Math.exp(-2.35 * dt);
      f.vy *= Math.exp(-2.35 * dt);
      f.x += dt * (f.vx + 10 * Math.sin(0.56 * t) + 18 * Math.sin(f.phase + t * 0.97) + 5);
      f.y += dt * (f.vy + 13 + f.z * f.z * 40);
      if (f.y > H + 6) {
        flakes[i] = makeFlake(false);
        continue;
      }
      if (f.x > W + 6) f.x = -5;
      else if (f.x < -6) f.x = W + 4;
      let k = 0.2 + 0.65 * f.z;
      for (let a of decks) {
        if (f.x < a.left || f.x > a.right) continue;
        const rim = rimAt(a, f.x);
        if (f.y >= rim - 4 && f.y < rim + 2 && f.z < 0.56 && dt && rand() < 0.12) {
          f.y = -12;
          break;
        }
        if (f.y > rim && f.y < a.bottom) {
          k *= 0.1;
          break;
        }
      }
      c.globalAlpha = k;
      const size = 0.45 + 1.6 * f.z * f.z;
      if (f.star && f.z > 0.4) sparkle(c, f.x, f.y, 2 + size * 1.7, '#fffbde');
      else {
        if (f.z > 0.93) glow(c, f.x, f.y, size * 2.8, '#c1efffc0');
        dot(c, f.x, f.y, size, '#f0fbff');
      }
    }
    for (let a of particles) {
      a.age += dt;
      let q = 1 - a.age / a.life;
      if (q < 0) continue;
      a.x += a.vx * dt;
      a.y += a.vy * dt;
      a.vy += a.g * dt;
      a.vx *= Math.exp(-2 * dt);
      c.globalAlpha = Math.min(1, q * 1.9);
      if (a.gold) sparkle(c, a.x, a.y, 2.4 * a.r * q, '#ffea89');
      else dot(c, a.x, a.y, a.r * (0.25 + q * 0.75), '#ecfaff');
    }
    particles = particles.filter((a) => a.life > a.age);
    c.restore();
  }
  const comet: Spark[] = [];
  function fly(dt: number, t: number) {
    if (!showFlight || !playing || t < 2.05) return;
    const w = santaWidth,
      elem = sleigh;
    if (flight > 1.56) {
      flight = 0;
      prevX = -100;
      comet.length = 0;
    }
    const x = (W + w * 1.06) * flight - w - 6;
    const y =
      skyY +
      Math.min(22, 0.022 * H, w * 0.065) * Math.sin(flight * tau * 1.7 + 0.8) +
      3 * Math.cos(t * 3) +
      mouse.dy * 9;
    const angle = -4 + 5 * Math.cos(flight * 10.7 + 0.8) + 1.8 * Math.sin(t * 2.2);
    elem.style.transform = 'translate3d(' + x + 'px,' + (y - w * 0.1485) + 'px,0) rotate(' + angle + 'deg)';
    if (x > prevX && x < W + 32 && dt > 0) {
      const n = Math.min(15, Math.ceil((x - prevX) / 2.3));
      for (let i = 0; i < n; i++)
        comet.push({
          x: x + w * 0.065 - rand() * 6,
          y: y + w * 0.064 + rand() * 6,
          a: 0,
          r: rand() ** 2 * 2.1 + 0.4,
          vy: (rand() - 0.6) * 37,
          vx: (rand() - 0.5) * 12,
          star: rand() < 0.13,
        });
    }
    prevX = x;
    const c = tc;
    c.clearRect(0, 0, W, H);
    c.save();
    for (let a of comet) {
      a.a += dt;
      a.x += a.vx * dt;
      a.y += (a.vy + a.a * 28) * dt;
      let q = 1 - a.a / 1.44;
      if (q < 0) continue;
      c.globalAlpha = q * 0.92;
      if (a.star) {
        glow(c, a.x, a.y, a.r * 6, '#ffdc4f7a');
        sparkle(c, a.x, a.y, a.r * 3, '#ffedac');
      } else dot(c, a.x, a.y, a.r * (q + 0.2), '#ffe77b');
    }
    c.restore();
    while (comet.length && comet[0].a >= 1.44) comet.shift();
    flight += dt / flightTime;
  }
  function schedule() {
    if (!disposed && !frame && !document.hidden && !contrast.matches) frame = requestAnimationFrame(draw);
  }
  function requestMeasure() {
    dirty = true;
    schedule();
  }
  function requestLayout() {
    resize = true;
    requestMeasure();
  }
  function draw(now: number) {
    frame = 0;
    if (disposed || !sky.isConnected || contrast.matches || document.hidden) return;
    if (playing && last && now - last < 1000 / 32) {
      schedule();
      return;
    }
    const dt = playing && last ? Math.min(0.075, (now - last) / 1000) : 0;
    last = now;
    const previous = elapsed;
    elapsed = playing ? elapsed + dt : 4;
    const t = elapsed,
      m = mouse;
    // Width observers cannot see the transform as a lane settles into place.
    if (playing && now < followUntil) dirty = true;
    const redrawBanks = dirty || previous < 2.6;
    if (resize) {
      resize = false;
      bounds = sky.getBoundingClientRect();
      W = bounds.width;
      H = bounds.height;
      if (!W || !H) {
        resize = true;
        return;
      }
      D = Math.min(1.5, devicePixelRatio, 2100 / W);
      topY =
        (host!.querySelector('.pos-workspace-panel')?.getBoundingClientRect().top ?? bounds.top + 42) -
        bounds.top;
      fc = canvas('flakes');
      tc = canvas('tails');
      banks = canvas('banks');
      flakes = Array.from({ length: Math.min(450, Math.max(85, Math.round((W * H) / 3600))) }, () =>
        makeFlake(true),
      );
      prevX = -100;
      comet.length = 0;
      backdrop();
      greenery();
    }
    if (dirty) measure();
    if (redrawBanks) drawBanks(banks, W, H, decks, t);
    m.dx += ((m.x > 0 ? m.x / W - 0.5 : 0) - m.dx) * dt * 4;
    m.dy += ((m.y > 0 ? m.y / H - 0.5 : 0) - m.dy) * dt * 4;
    aurora.style.transform =
      'translate3d(' +
      (m.dx * 34 + 26 * Math.sin(0.17 * t)) +
      'px,' +
      (m.dy * 28 + 13 * Math.cos(0.21 * t)) +
      'px,0)';
    town.style.transform = 'translate3d(' + -m.dx * 10 + 'px,0,0)';
    illuminate(t);
    fly(dt, t);
    snowField(dt, t);
    if (playing) schedule();
  }
  function resume() {
    playing = !motion.matches;
    last = 0;
    requestLayout();
  }
  const resizeObserver = new ResizeObserver((entries) => {
    if (entries.some((entry) => entry.target === sky)) requestLayout();
    else requestMeasure();
  });
  const watched = new Set<Element>();
  function observeSurfaces() {
    followUntil = performance.now() + 500;
    const targets = host!.querySelectorAll(
      '.pos-nav-glass,.pos-utility-glass,.order-grid-stage,.pos-orders-tab-host,.order-grid-stage .pos-enter',
    );
    const current = new Set(targets);
    watched.forEach((n) => {
      if (!current.has(n)) {
        resizeObserver.unobserve(n);
        watched.delete(n);
      }
    });
    targets.forEach((n) => {
      if (!watched.has(n)) {
        resizeObserver.observe(n);
        watched.add(n);
      }
    });
    requestMeasure();
  }
  const changes = new MutationObserver((records) => {
    if (
      records.some((r) =>
        [...r.addedNodes, ...r.removedNodes].some(
          (n) =>
            n instanceof Element &&
            (n.matches(
              '.pos-nav-glass,.pos-utility-glass,.order-grid-stage,.pos-orders-tab-host,.pos-enter,.order-card-glass',
            ) ||
              n.querySelector('.order-grid-stage,.pos-orders-tab-host,.order-card-glass,.pos-nav-glass')),
        ),
      )
    )
      observeSurfaces();
  });
  resizeObserver.observe(sky);
  observeSurfaces();
  changes.observe(host, { subtree: true, childList: true });
  const stop = new AbortController();
  const opts = { signal: stop.signal, passive: true };
  motion.addEventListener('change', resume, opts);
  contrast.addEventListener('change', resume, opts);
  document.addEventListener('visibilitychange', resume, opts);
  host.addEventListener('scroll', requestMeasure, { ...opts, capture: true });
  host.addEventListener('pointermove', pointer, opts);
  host.addEventListener('pointerdown', pointer, opts);
  // Measure final positions after a card enters or the page slides into place.
  host.addEventListener('animationend', requestMeasure, opts);
  window.addEventListener('resize', requestLayout, opts);
  schedule();
  return {
    setDay(next: boolean) {
      if (next !== day) {
        day = next;
        requestLayout();
      }
    },
    dispose() {
      disposed = true;
      cancelAnimationFrame(frame);
      resizeObserver.disconnect();
      changes.disconnect();
      stop.abort();
    },
  };
}
