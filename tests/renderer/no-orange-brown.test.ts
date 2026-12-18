import assert from 'node:assert/strict';
import { readdirSync, readFileSync } from 'node:fs';
import path from 'node:path';
import test from 'node:test';

// Founder 07/12/2026: «βγάλε το πορτοκαλί/καφέ χρώμα όπου υπάρχει και αντικατάστησέ το με κίτρινο», on both tills.
// Attention is the brand yellow (#facc15) for icons, dots, lines and fills; its words are the dark ink on light
// surfaces, where yellow cannot be read, and yellow on dark ones. The Tailwind amber and orange steps carry it, so a
// class such as text-amber-700 may stay. Not covered: a colour the store chose and the delivery platforms' own brands.
const srcRoot = path.join(process.cwd(), 'src');

const ALLOWED: Record<string, RegExp> = {
  // The platforms' brand colours (efood, Wolt, BOX).
  'renderer/utils/plugin-icons.tsx': /#(?:ff6b00|ff8000|ffc244)/i,
  // The mirror of shared/types, which no till screen reads.
  'repo-shared/types/table-status.ts': /#f59e0b/i,
};

const isOrangeOrBrown = (hex: string): boolean => {
  const h = hex.length < 6 ? hex.slice(0, 3).split('').map(c => c + c).join('') : hex.slice(0, 6);
  const [r, g, b] = [0, 2, 4].map(i => parseInt(h.slice(i, i + 2), 16) / 255);
  const max = Math.max(r, g, b);
  const chroma = max - Math.min(r, g, b);
  if (chroma < 0.12) return false;
  const lightness = (max + Math.min(r, g, b)) / 2;
  let hue =
    max === r ? 60 * (((g - b) / chroma) % 6) : max === g ? 60 * ((b - r) / chroma + 2) : 60 * ((r - g) / chroma + 4);
  if (hue < 0) hue += 360;
  // Orange, amber and brown, and the dark golds that read as brown.
  return (hue >= 12 && hue < 44) || (hue >= 44 && hue < 56 && lightness < 0.42);
};

const coloursIn = (line: string): Array<{ text: string; hex: string }> => [
  ...[...line.matchAll(/#([0-9a-f]{8}|[0-9a-f]{6})\b/gi)].map(m => ({ text: m[0], hex: m[1] })),
  ...[...line.matchAll(/rgba?\(\s*(\d+)[\s,]+(\d+)[\s,]+(\d+)/g)].map(m => ({
    text: m[0],
    hex: [m[1], m[2], m[3]].map(x => Number(x).toString(16).padStart(2, '0')).join(''),
  })),
];

const sources = (dir: string): string[] =>
  readdirSync(dir, { withFileTypes: true }).flatMap(entry => {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) return /^(?:__tests__|locales)$/.test(entry.name) ? [] : sources(full);
    return /\.(?:tsx?|css)$/.test(entry.name) && !/\.test\./.test(entry.name) ? [full] : [];
  });

// Only the cashier's warning heart uses orange. Other warning icons keep the brand yellow.
const isHealthHeart = (rel: string, line: string) =>
  rel === 'renderer/components/recovery/till-health.css' &&
  /^(?:\.dark )?button\.till-health-launcher\[data-heart-tone='attention'\] \{ color: #(?:f68a1e|ffac54); \}$/.test(line.trim());

test('orange and brown stay out of Windows screens except for the approved colours', () => {
  for (const hex of ['f59e0b', 'd97706', 'b45309', '92400e', 'fbbf24', 'f97316', 'ca8a04', 'a16207']) {
    assert.ok(isOrangeOrBrown(hex), `#${hex} reads as orange or brown`);
  }
  for (const hex of ['facc15', 'fde047', 'eab308', 'fef9c3', 'ef4444', '22c55e', '71717a', '18181b']) {
    assert.ok(!isOrangeOrBrown(hex), `#${hex} does not`);
  }
  const hits = sources(srcRoot).flatMap(file => {
    const rel = path.relative(srcRoot, file).replace(/\\/g, '/');
    return readFileSync(file, 'utf8')
      .split(/\r?\n/)
      .flatMap((line, i) =>
        coloursIn(line)
          .filter(c => isOrangeOrBrown(c.hex) && !ALLOWED[rel]?.test(c.text) && !isHealthHeart(rel, line))
          .map(c => `${rel}:${i + 1} ${c.text}`),
      );
  });
  assert.deepEqual(hits, []);
});

test('every amber and orange step, and the brown yellows, are remapped', () => {
  for (const file of ['index.css', path.join('renderer', 'styles', 'globals.css')]) {
    const css = readFileSync(path.join(srcRoot, file), 'utf8');
    for (const name of ['amber', 'orange']) {
      for (const step of [50, 100, 200, 300, 400, 500, 600, 700, 800, 900, 950]) {
        assert.match(css, new RegExp(`--color-${name}-${step}: #[0-9a-f]{6};`), `${file}: ${name}-${step}`);
      }
    }
    for (const step of [600, 700, 800, 900, 950]) assert.match(css, new RegExp(`--color-yellow-${step}: #[0-9a-f]{6};`));
  }
});

test('attention words are the dark ink on light and yellow on dark; the mark is yellow in both', () => {
  const css = readFileSync(path.join(srcRoot, 'renderer', 'styles', 'glassmorphism.css'), 'utf8').replace(/\r\n/g, '\n');
  assert.deepEqual([...css.matchAll(/--pos-s-warn: ([^;]+);/g)].map(m => m[1]), ['#facc15', '#facc15']);
  assert.deepEqual([...css.matchAll(/--pos-s-warn-ink: ([^;]+);/g)].map(m => m[1]), ['#18181b', '#facc15']);
  const ink = css.match(/html:not\(\.dark\) :is\(([^\n]+?)\):not\(svg\) \{ color: #18181b; \}/);
  assert.ok(ink, 'the ink rule for light surfaces');
  for (const name of ['.text-amber-500', '.text-amber-600', '.text-orange-600', '.text-yellow-600', '.text-\\(--pos-s-warn\\)']) {
    assert.ok(ink[1].split(', ').includes(name), name);
  }
  // A dark step (text-amber-800 without a dark: pair) stays readable on a dark surface.
  for (const name of ['amber', 'orange', 'yellow']) {
    for (const step of [600, 700, 800, 900]) assert.ok(css.includes(`  --color-${name}-${step}: #facc15;`), `${name}-${step}`);
  }
});
