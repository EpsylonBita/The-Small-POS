export interface Deck {
  left: number;
  right: number;
  top: number;
  bottom: number;
  radius: number;
  kind: 'rail' | 'tabs' | 'row';
  last: number;
}
export function collectSurfaces(host: HTMLElement, bounds: DOMRect): Deck[] {
  const elements = host.querySelectorAll<HTMLElement>(
    '.pos-nav-glass,.pos-utility-glass,.pos-orders-tab-host .order-tab-strip,.order-grid-stage .order-card-glass',
  );
  const grid = host.querySelector('.order-grid-stage')?.getBoundingClientRect();
  const decks: Deck[] = [];
  for (const el of elements) {
    const box = el.getBoundingClientRect();
    if (!box.width || !box.height || box.bottom < bounds.top || box.top >= bounds.bottom) continue;
    const kind = el.matches('.order-card-glass') ? 'row' : el.matches('.order-tab-strip') ? 'tabs' : 'rail';
    if (kind === 'row' && grid && (box.bottom < grid.top || box.top >= grid.bottom)) continue;
    const radius = Math.min(
      box.width / 2,
      box.height / 2,
      parseFloat(getComputedStyle(el).borderTopLeftRadius) || 0,
    );
    decks.push({
      kind,
      radius,
      left: box.left - bounds.left,
      right: box.right - bounds.left,
      top: kind === 'row' && grid && box.top < grid.top - 1 ? -100 : box.top - bounds.top,
      bottom: box.bottom - bounds.top,
      last: -1,
    });
  }
  return decks;
}
// Both edges use the same circular profile as the actual glass.
export function rimAt(d: Deck, x: number) {
  const radius = d.radius;
  const arc = Math.max(0, d.left + radius - x, x - d.right + radius);
  return d.top + radius - Math.sqrt(Math.max(0, radius * radius - arc * arc));
}
function railCap(c: CanvasRenderingContext2D, d: Deck, depth: number) {
  const r = d.radius,
    w = d.right - d.left,
    h = Math.min(9, r * 0.25);
  // A short straight section between two quarter circles accommodates both rails.
  const span = Math.PI * r + w - 2 * r;
  if (span <= 0) return;
  const trace = (index: number, outer: boolean) => {
    const s = (index * span) / 96,
      t = Math.min(0, s - (Math.PI * r) / 2) + Math.max(0, s - span + (Math.PI * r) / 2);
    const a = t / Math.max(r, 1);
    const center = Math.min(w - r, Math.max(r, r + s - (Math.PI * r) / 2));
    const edge = Math.sin((Math.cos(a) * Math.PI) / 2);
    const drift = 0.32 * Math.cos(a * 8) + 0.22 * Math.sin(a * 17);
    const offset = outer ? h + drift : -(h * 0.48 + 0.48 * Math.cos(a * 13) + 0.33 * Math.sin(a * 7));
    const rad = r + offset * edge * depth;
    c.lineTo(center + rad * Math.sin(a), r - rad * Math.cos(a));
  };
  c.beginPath();
  for (let j = 0; j <= 96; j++) trace(j, true);
  for (let j = 96; j >= 0; j--) trace(j, false);
  c.closePath();
  const g = c.createRadialGradient(w / 2, r, Math.max(0, r - h * 0.62), w / 2, r, r + h);
  g.addColorStop(0, '#a5c6e8');
  g.addColorStop(0.38, '#dbf3ff');
  g.addColorStop(0.86, '#fff');
  c.fillStyle = g;
  c.fill();
}
function rowCap(c: CanvasRenderingContext2D, d: Deck, h: number, phase: number) {
  const w = d.right - d.left,
    r = d.radius,
    step = 5;
  c.beginPath();
  for (const side of [1, -1]) {
    const n = Math.ceil(w / step);
    for (let j = 0; j <= n; j++) {
      const x = ((side === 1 ? j : n - j) / n) * w;
      const dist = Math.min(x, w - x);
      const k = Math.max(0, Math.min(1, (dist - r * 0.38) / Math.max(1, r * 1.6)));
      const bank =
        0.91 +
        0.16 * Math.sin(x * 0.018 + phase) +
        0.11 * Math.cos(x * 0.033) +
        0.08 * Math.sin(x * 0.185 + phase) +
        0.05 * Math.cos(x * 0.31);
      const y =
        side === 1 ? -h * bank : h * (0.4 + 0.11 * Math.cos(x * 0.096 + phase) + 0.07 * Math.cos(x * 0.17));
      c.lineTo(x, k * y + (1 - k) * 2.6);
    }
  }
  c.closePath();
  const g = c.createLinearGradient(0, -h, 0, h * 0.58);
  g.addColorStop(0, '#fff');
  g.addColorStop(0.62, '#f1faff');
  g.addColorStop(1, '#beddf6');
  c.fillStyle = g;
  c.fill();
}
export function drawBanks(
  c: CanvasRenderingContext2D,
  width: number,
  height: number,
  decks: Deck[],
  time: number,
) {
  c.clearRect(0, 0, width, height);
  let row = 0;
  for (const d of decks) {
    if (d.top < 0) continue;
    const rail = d.kind === 'rail',
      bar = d.kind === 'tabs';
    const start = rail ? (d.left > width / 2 ? 0.95 : 1.18) : bar ? 1.34 : 1.49 + Math.min(8, row++) * 0.08;
    const t = Math.max(0, Math.min(1, (time - start) / 0.43));
    if (!t) continue;
    const depth = 1 - (1 - t) ** 3;
    c.save();
    c.translate(d.left, d.top);
    c.shadowColor = '#35598950';
    c.shadowOffsetY = 1;
    c.shadowBlur = 2;
    c.globalAlpha = Math.min(1, t * 3);
    if (rail) railCap(c, d, depth);
    else rowCap(c, d, (bar ? 8 : 5.7) * depth, row * 4);
    c.restore();
  }
}
