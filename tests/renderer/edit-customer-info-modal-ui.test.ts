import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import path from 'node:path';

const projectRoot = process.cwd();
const modalPath = path.join(projectRoot, 'src', 'renderer', 'components', 'modals', 'EditCustomerInfoModal.tsx');
const source = readFileSync(modalPath, 'utf8');

// Round 309 (live QA, Greek/light, 1282x802): the modal stuffed the intro, every field AND the Save/Cancel
// buttons into one `overflow-y-auto max-h-[70vh]` wrapper, so the notes field was clipped at the bottom and
// the actions only appeared after scrolling. The modal is now a bounded flex column -- a quiet header, a
// single inner scroll body (LiquidGlassModal's flex-1 / min-h-0 / overflow-y-auto content), and a fixed
// footer (the footer prop, rendered flex-shrink-0 below the body) -- so Cancel/Save are visible on first
// open. UI/layout-only: onSave, validation, payload shape, address workflow, and gating are untouched.

test('EditCustomerInfoModal frosts fields and preserves the address bindings', () => {
  assert.match(source, /const editCustomerInputClass =/);
  // founder 11/11/2026: the shared frosted field supplies theme-aware focus.
  assert.match(source, /liquid-glass-modal-input pos-glass-field min-h-touch w-full px-4 py-2\.5/);
  // founder 11/11/2026: decorative field icons share the calm neutral token.
  assert.match(source, /w-5 h-5 liquid-glass-modal-field-icon/);
  assert.match(source, /className=\{editCustomerInputClass\}/);
  // No form field was removed (name / phone / address / postal / floor / ringer / notes still bound).
  for (const field of ['name', 'phone', 'address', 'postal_code', 'delivery_floor', 'name_on_ringer', 'notes']) {
    assert.match(source, new RegExp(`handleInputChange\\('${field}'`), `the ${field} field must remain`);
  }
});

test('Round 309: Save/Cancel live in a fixed, visible footer (not inside the scroll body)', () => {
  // The modal uses LiquidGlassModal's footer prop, which renders flex-shrink-0 below the scroll body, so
  // the actions are reachable on first open without scrolling.
  const footerStart = source.indexOf('footer={(');
  assert.notEqual(footerStart, -1, 'the modal must use the LiquidGlassModal footer prop');
  // The footer prop closes before the modal body (the intro paragraph is the first body node).
  const footerEnd = source.indexOf("t('modals.editCustomer.updateMessage'", footerStart);
  assert.ok(footerEnd > footerStart, 'the footer prop must close before the modal body');
  const footer = source.slice(footerStart, footerEnd);

  assert.match(footer, /className="pos-service-footer"/);
  assert.match(footer, /onClick=\{handleClose\}\s+className="pos-service-action"/);
  assert.match(footer, /onClick=\{handleSave\}\s+disabled=\{isSaving \|\| isValidatingDelivery \|\| \(orderCount > 1 && !selectedAddressDetails &&\s+!hasCustomerEditChanges\(customerInfo, initialCustomerInfo\)\)\}\s+className="pos-service-action pos-service-primary"/);
  assert.doesNotMatch(footer, /backdrop-blur|bg-white/);
});

test('all seven customer fields have labels scoped to this instance', () => {
  assert.match(source, /const fieldId = useId\(\)/);
  for (const key of ['name', 'phone', 'address', 'postal_code', 'delivery_floor', 'name_on_ringer', 'notes']) {
    const id = '{`${fieldId}-' + key + '`}';
    assert.ok(source.includes('htmlFor=' + id) && source.includes('id=' + id), key);
  }
});

test('Round 309: a single bounded scroll body -- the old inner max-h wrapper that swallowed the footer is gone', () => {
  // The custom inner scroll wrapper (which clipped the notes field and pushed the actions below the fold)
  // is removed; the body is LiquidGlassModal's own flex-1 / min-h-0 / overflow-y-auto / scrollbar-hide content.
  assert.doesNotMatch(source, /overflow-y-auto max-h-\[70vh\]/);
  // The actions are no longer an in-body row above an extra closing wrapper div.
  assert.doesNotMatch(source, /<div className="flex gap-3">\s*<button[\s\S]*?onClick=\{handleClose\}/);
  // The modal is rendered through LiquidGlassModal (bounded flex-column shell with the footer prop).
  assert.match(source, /<LiquidGlassModal/);
  assert.match(source, /size="xl"/);
});

test('Round 309: touch-first + on-palette (no hover, no native title tooltip, no blue/cyan/sky/purple/violet)', () => {
  // No pointer-only hover affordances anywhere.
  assert.doesNotMatch(source, /hover:/);
  // The only `title=` is the LiquidGlassModal heading prop -- never a native DOM tooltip on a control.
  const titles = source.match(/\btitle=/g) ?? [];
  assert.equal(titles.length, 1, 'the only title= must be the modal heading prop');
  assert.match(source, /title=\{t\('modals\.editCustomer\.title'\)\}/);
  // On-palette only: the pre-existing blue address spinner + "validating" text were moved to amber.
  assert.doesNotMatch(source, /\b(?:bg|text|border|from|to|ring)-(?:blue|cyan|sky|purple|violet|indigo)-/);
  assert.match(source, /border-\(--pos-s-border\) border-t-amber-500/);
  assert.match(source, /text-amber-500 text-sm/);
});

// founder 11/11/2026: meaning-based groups, unclipped floating suggestions and animated validation.
test('EditCustomerInfoModal uses frosted groups and preserves suggestion overlay geometry', () => {
  assert.match(source, /pos-service-group grid grid-cols-1 gap-3 sm:grid-cols-2/);
  assert.match(source, /absolute z-9999 w-full mt-1 pos-glass-form-card customer-edit-suggestions p-2! space-y-2 shadow-lg max-h-48 overflow-y-auto scrollbar-hide/);
  assert.match(source, /pos-glass-tap-card min-h-touch w-full px-4 py-3 text-left focus-visible:outline-2/);
  assert.match(source, /hasDeliveryPro && validationResult && \(\s*<motion.div/);
  assert.match(source, /useReducedMotion\(\)/);
  assert.match(source, /duration: reduceMotion \? 0 : 0\.24/);
});
