import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import path from 'node:path';

const modalSource = readFileSync(path.join(process.cwd(), 'src/renderer/components/modals/SplitPaymentModal.tsx'), 'utf8');
const glassCss = readFileSync(path.join(process.cwd(), 'src/renderer/styles/glassmorphism.css'), 'utf8');
const splitCss = readFileSync(path.join(process.cwd(), 'src/renderer/components/modals/split-payment-modal.css'), 'utf8');


test('split payment preserves one bounded scroll body and a separate footer', () => {
  assert.match(modalSource, /contentClassName="split-content flex min-h-0 flex-col overflow-hidden"/);
  assert.match(modalSource, /split-body relative flex min-h-0 flex-1 flex-col/);
  assert.match(modalSource, /split-scroll min-h-0 flex-1 overflow-y-auto scrollbar-hide/);
  assert.doesNotMatch(modalSource, /pb-24|scroll-pb-24/);
  assert.equal((modalSource.match(/overflow-y-auto/g) ?? []).length, 1);
  assert.match(modalSource, /footer=\{footer\}/);
  assert.doesNotMatch(modalSource, /max-h-\[(380|500)px\]/);
});

test('empty by-items people stay compact while assigned portions retain their details', () => {
  assert.match(modalSource, /portion\.status === 'draft' && portion\.items\.length === 0 && portion\.amount <= 0\.009 && portion\.discountAmount <= 0\.009/);
  const items = modalSource.slice(modalSource.indexOf('const renderByItemsTab'), modalSource.indexOf('const footer ='));
  assert.match(items, /renderPersonHeader\(portion\)/);
  assert.match(items, /splitPayment\.noItems/);
  assert.match(items, /renderMethodToggle\(portion\)\}\s*\{!isEmptyByItemsPortion\(portion\) && renderPortionDetails\(portion\)/);
  assert.match(modalSource, /<MenuAmount amount=\{portion\.amount\} currency=\{currency\}/);
  assert.equal((modalSource.match(/renderPortionDetails\(portion\)/g) ?? []).length, 2);
});

test('split, receipt and tender choices use the dashboard selection colors', () => {
  assert.match(modalSource, /order-tab-strip split-switch split-modes/);
  for (const value of ['activeTab', 'receiptMode', 'portion.method']) {
    assert.equal(modalSource.split('aria-pressed={' + value + ' === ').length - 1, 2);
  }
  assert.match(splitCss, /\.split-switch::before \{[^}]*background: var\(--pos-glass-gold\), var\(--pos-s-sel-bg\)/);
  assert.match(splitCss, /button\[aria-pressed="true"\] \{ color: var\(--pos-s-sel-fg\)/);
  assert.doesNotMatch(modalSource, /<[a-z][^>]*\stitle=/);
  assert.doesNotMatch(modalSource, /hover:/);
});

test('zero-discount portions suppress redundant subtotal and discount rows', () => {
  assert.match(modalSource, /const hasDiscount = portion\.discountAmount > 0\.009;/);
  assert.match(modalSource, /\{hasDiscount && \(\s*<>[\s\S]*?modals\.orderDetails\.subtotal[\s\S]*?modals\.orderDetails\.discount/);
  assert.match(modalSource, /splitPayment\.payable/);
});

test('both views share frosted cards, fields and touch-sized controls', () => {
  assert.equal((modalSource.match(/className="pos-glass-form-card split-person"/g) ?? []).length, 2);
  assert.match(splitCss, /:is\(\.split-person, \.split-product\) \{[^}]*background: var\(--split-pane\);[^}]*box-shadow: var\(--split-edge\);/);
  assert.match(splitCss, /\.split-switch > button \{[^}]*min-height: 44px/);
  assert.match(splitCss, /\.split-payment-confirm \{[^}]*background: var\(--pos-glass-gold\)[^}]*box-shadow: var\(--pos-s-depth-yellow\)/);
  assert.match(splitCss, /\.split-payment-confirm:disabled \{[^}]*cursor: not-allowed/);
  assert.match(modalSource, /className="liquid-glass-modal-input pos-glass-field min-h-touch w-full py-2 pl-12 pr-3 text-base tabular-nums font-medium disabled:cursor-not-allowed disabled:opacity-70"/);
  assert.equal((modalSource.match(/\{addPersonButton\}/g) ?? []).length, 2);
  assert.equal((modalSource.match(/renderPersonHeader\(portion\)/g) ?? []).length, 2);
  assert.match(modalSource, /className="pos-icon-btn pos-icon-btn--danger"/);
  assert.doesNotMatch(modalSource, /border-dashed/);
  assert.doesNotMatch(modalSource, /bg-slate-100\/80|bg-white\/80|bg-slate-500\/1[05]/);
});

test('assignment uses the shared picker and lets Escape dismiss it independently', () => {
  assert.match(glassCss, /::picker\(select\) \{[^}]*background: var\(--pos-list-fill\)/);
  assert.match(modalSource, /<select\s+aria-label=\{item.name\}/);
  assert.match(modalSource, /event.key === 'Escape' && event.currentTarget.matches\(':open'\)/);
  assert.match(modalSource, /portions.filter\(portion => portion.status !== 'paid'\)/);
  assert.match(modalSource, /assignItem\(itemIndex, event.target.value \|\| null\)/);
});

test('split glass reveals respect reduced motion and keep checkout actions independent', () => {
  assert.match(modalSource, /const reduceMotion = useReducedMotion\(\);/);
  assert.match(modalSource, /initial: reduceMotion \? false as const : \{ opacity: 0, height: 0, y: 12, overflow: 'hidden' \}/);
  assert.match(modalSource, /animate: \{ opacity: 1, height: 'auto', y: 0, overflow: 'visible' \}/);
  assert.match(modalSource, /duration: reduceMotion \? 0 : 0\.24, ease: \[0\.2, 0\.8, 0\.2, 1\]/);
  assert.doesNotMatch(modalSource, /AnimatePresence mode="wait"|animate-in|border-t\b/);
  assert.match(splitCss, /@media \(prefers-reduced-motion: no-preference\)[\s\S]*animation: split-appear/);
  assert.match(modalSource, /className="split-payment-footer"/);
  assert.doesNotMatch(modalSource, /bg-\(--pos-s-surface\) px-6 pb-5 pt-2/);
  assert.match(modalSource, /\[&>\.liquid-glass-modal-header\]:border-b-0!/);
  // The notice's obsolete tender text unmounts immediately; only its empty visual wrapper exits.
  assert.match(modalSource, /useIsPresent\(\) \? children : null/);
});
