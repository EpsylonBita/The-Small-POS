import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import path from 'node:path';

const read = (file: string) => readFileSync(path.join(process.cwd(), 'src/renderer', file), 'utf8');
const css = read('styles/page-surfaces.css');

test('page glass is opt-in and leaves the dashboard, hosted views and second displays alone', () => {
  const layout = read('components/RefactoredMainLayout.tsx');
  const scope = layout.match(/<PageLoadMotion\b[^>]*data-pos-page=\{([^}]+)\}/)?.[1] ?? '';
  for (const id of ['dashboard', 'settings', 'customer_display', 'kitchen_display', 'efood_partner']) {
    assert.ok(scope.includes("'" + id + "'"), id);
  }
  assert.match(scope, /includes\(currentView\)\s*\? undefined\s*: currentView/);
  assert.match(css, /\[data-pos-page\] \[data-page-part="canvas"\]/);
  assert.match(css, /--page-fill:\s*var\(--modal-glass-sheen\), var\(--modal-glass\)/);
  assert.doesNotMatch(css, /backdrop-filter:\s*blur|:hover\b/);
});

test('cashier pages share light and dark glass across panels, controls and compact calendars', () => {
  const controls = read('styles/liquid-surfaces.css');
  assert.match(css, /\[data-pos-page\] :is\(\.pos-group, \.pos-card, \.pos-checks,[^{}]+\{\s*background: var\(--page-fill\)/);
  assert.match(css, /\[data-page-part="day"\]\[aria-current="date"\][^}]*var\(--pos-s-sel-bg\)/);
  assert.match(css, /\[data-page-part="segments"\] \.pos-choice:not\(\.is-selected\)[^}]*background: transparent/);
  assert.match(controls, /\.kit-date-picker\s*\{[^}]*var\(--pos-list-fill\)[^}]*var\(--pos-list-motion\)/);
  assert.match(controls, /\.liquid-glass-modal-button\[aria-pressed="true"\][^}]*var\(--pos-glass-gold\)/);
  assert.match(controls, /prefers-reduced-transparency: reduce/);
  for (const [area, page] of [['restaurant', 'ReservationsView'], ['hotel', 'HousekeepingView'], ['salon', 'StaffScheduleView']]) {
    const view = read('pages/verticals/' + area + '/' + page + '.tsx');
    assert.match(view, /data-page-part="canvas"/);
    assert.match(view, /pos-card|data-page-part="panel"/);
  }
});

test('stock and appointment accents, cancelled tickets and picked cards keep their state indicators', () => {
  assert.match(read('pages/InventoryPage.tsx'), /data-page-part="metric"[^>]*border-t-2/);
  assert.match(read('pages/verticals/salon/AppointmentsView.tsx'), /data-page-part="appointment"[^>]*statusConfig\[apt\.status\]\.border/);
  assert.match(read('pages/OrdersPage.tsx'), /data-page-part="ticket"[^>]*pos-neon-bad/);
  assert.match(css, /\[data-page-part="ticket"\]:not\(\.pos-neon-bad, \.border-cyan-500, \.border-cyan-600\)/);
  assert.match(css, /\[data-page-part="panel"\]\.ring-2\s*\{[^}]*var\(--pos-s-sel-bg\)/);
  assert.match(css, /\[data-page-part="primary"\]\s*\{[^}]*var\(--pos-glass-gold\)/);
});

test('only local display management joins page glass, preserving ready and rush indicators', () => {
  for (const [file, id] of [['CustomerDisplayPage', 'customer_display'], ['KitchenDisplayPage', 'kitchen_display']]) {
    const source = read('pages/' + file + '.tsx');
    assert.ok(source.includes('data-pos-page={externalWindow ? undefined : "' + id + '"}'));
    assert.doesNotMatch(source, /data-depth="off"/);
  }
  assert.match(css, /\[data-pos-page="kitchen_display"\] \[data-page-part="kitchen"\]\s*\{[^}]*background:\s*var\(--page-fill\);[^}]*\}/);
  assert.doesNotMatch(css, /\[data-page-part="(?:phase|kitchen)"\]\s*\{[^}]*(?:border-color|box-shadow):/);
});

test('the dispatch pairing panel and native confirmation reuse shared glass', () => {
  const folder = 'features/delivery-dispatch/';
  assert.match(read(folder + 'DriverPhonesView.tsx'), /<dialog ref=\{ref\} className="driver-phones-dialog pos-dialog-glass"/);
  const styles = read(folder + 'driver-phones.css');
  assert.match(styles, /\.driver-phones__pair-box\s*\{[^}]*var\(--modal-glass-card\)/);
  assert.match(styles, /button\[aria-pressed='true'\]\s*\{[^}]*var\(--pos-glass-gold\)/);
});
