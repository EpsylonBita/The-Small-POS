import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import path from 'node:path';

const projectRoot = process.cwd();
const modalPath = path.join(projectRoot, 'src', 'renderer', 'components', 'modals', 'EditOptionsModal.tsx');
const source = readFileSync(modalPath, 'utf8');

const css = readFileSync(path.join(path.dirname(modalPath), 'order-actions.css'), 'utf8');

test('EditOptionsModal groups four touch actions into a single frosted list', () => {
  assert.match(source, /<LiquidGlassModal/);
  assert.match(source, /title=\{t\('modals\.editOptions\.title'\)\}/);
  assert.match(source, /className="order-action-panel order-edit-list"/);
  assert.equal((source.match(/className="order-edit-row"/g) ?? []).length, 4);
  assert.match(css, /\.order-action-panel \{[^}]*background: var\(--modal-glass-card\)/);
  assert.match(css, /\.order-edit-row \{[^}]*min-height: 64px/);
  assert.match(css, /\.order-edit-row:is\(:active, \[data-pressed\]\):enabled/);
  assert.match(css, /\.order-action-window :is\(\.order-tab, \.order-edit-row,[^)]*\):focus-visible/);
  assert.match(css, /prefers-reduced-motion: no-preference/);
  assert.doesNotMatch(source + css, /hover:|:hover|blue-|violet-|indigo-|cyan-|purple-/);
});

test('EditOptionsModal uses the dashboard strip with explicit choices and a locked payment hint', () => {
  for (const icon of ['UserRound', 'ClipboardList', 'CreditCard', 'DeliveryScooterIcon', 'ArrowRightLeft']) {
    assert.ok(source.includes('<' + icon + ' '), icon);
  }
  assert.match(source, /disabled=\{!canEditPayment\}/);
  assert.match(source, /paymentEditHint \|\| t\('orderDashboard\.paymentMethodEditUnavailable'\)/);
  assert.match(source, /canEditPayment \? <ChevronRight[^>]*> : <LockKeyhole/);
  assert.match(source, /orderCount === 1 && canChangeDriver && onChangeDriver/);
  assert.match(source, /orderCount === 1 && \(\s*<motion\.section[\s\S]*?className="order-tab-strip order-action-choices"/);
  assert.match(source, /aria-pressed=\{isActive\}\s+disabled=\{isActive\}/);
  assert.match(css, /\.order-action-choices \.order-tab\[aria-pressed="true"\][^{]*\{[^}]*var\(--pos-glass-gold\)/);
  assert.match(css, /\.order-edit-row:disabled \{[^}]*cursor: not-allowed/);
});

test('EditOptionsModal descriptions stay readable in both themes', () => {
  assert.equal((source.match(/className="order-action-hint"/g) ?? []).length, 5);
  assert.match(css, /\.order-action-hint \{[^}]*color: var\(--pos-s-muted\)/);
  assert.doesNotMatch(css, /(?:\.order-action-hint|\.order-edit-row:disabled) \{[^}]*opacity:/);
  assert.doesNotMatch(source, /(?<!dark:)(?:text|border)-white(?:\/\d+)?/);
});

test('EditOptionsModal keeps all callbacks + i18n keys and carries no native title tooltips', () => {
  // The only title= is the LiquidGlassModal component prop -- no native DOM tooltips on the cards.
  const titleAttrs = source.match(/\btitle=/g) ?? [];
  assert.equal(titleAttrs.length, 1, 'only the LiquidGlassModal title prop may use title=');

  // Business callbacks preserved (visual-only redesign).
  assert.match(source, /onClick=\{onEditInfo\}/);
  assert.match(source, /onClick=\{onEditOrder\}/);
  assert.match(source, /onClick=\{onEditPayment\}/);
  assert.match(source, /onClick=\{\(\) => onChangeOrderType\(type\)\}/);
  assert.match(source, /disabled=\{!canEditPayment\}/);

  // i18n keys preserved.
  for (const key of [
    'modals.editOptions.title',
    'modals.editOptions.message',
    'modals.editOptions.editCustomerInfo',
    'modals.editOptions.editOrderItems',
    'modals.editOptions.editPaymentMethod',
    'modals.editOptions.changeOrderType',
  ]) {
    assert.ok(source.includes(key), `i18n key ${key} must be preserved`);
  }
});
