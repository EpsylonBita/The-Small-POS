import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import path from 'node:path';

const source = readFileSync(
  path.join(process.cwd(), 'src', 'renderer', 'components', 'modals', 'MenuModal.tsx'),
  'utf8',
);

// Exercise the actual close callback with its captured dependencies. This keeps
// the durable draft ordering contract independent of dialog markup or formatting.
const makeCloseHarness = (overrides: Record<string, any> = {}) => {
  const calls: string[] = [];
  const bindings = {
    useCallback: (callback: (...args: any[]) => any) => callback,
    isOpen: true,
    closingDraft: { current: false },
    editSubmissionInFlight: { current: false },
    draftRecoveryInFlight: { current: false },
    checkoutPhase: 'editing',
    editMode: false,
    draftPersistence: {
      status: 'ready', error: null, isPending: () => false, hasSubmission: () => false, supersedesEdit: () => false,
      clear: async (completed: boolean) => { assert.equal(completed, false); calls.push('clear'); },
      setAsideEdit: async () => { calls.push('set-aside-edit'); },
    },
    onClose: () => calls.push('close'),
    setCloseRequested: (requested: boolean) => { assert.equal(requested, true); calls.push('close-pending'); },
    setCartItems: (items: unknown[]) => { assert.deepEqual(items, []); calls.push('empty-cart'); },
    toast: { error: () => calls.push('error') },
    t: (key: string) => key,
    ...overrides,
  };
  const start = source.indexOf('const requestClose = useCallback(');
  const end = source.indexOf('const handleMenuSurfaceClose = useCallback(', start);
  assert.ok(start >= 0 && end > start, 'both close callbacks must exist');
  const requestClose = new Function(...Object.keys(bindings),
    `${source.slice(start, end)}\nreturn requestClose;`)(...Object.values(bindings));
  return { calls, requestClose: requestClose as () => Promise<void>, bindings };
};

test('MenuModal reserves its full working height before async delivery data arrives', () => {
  assert.match(
    source,
    /size="full"\s*className="h-\[92vh\]"/,
    'delivery-zone and menu loading must not resize the modal shell after it opens',
  );
});

test('pickup customer popover is portaled app-level above the LiquidGlassModal viewport (z-index 20000)', () => {
  // The parent MenuModal is a LiquidGlassModal whose viewport is z-index 20000, so a
  // z-[1200] in-modal layer was mounted underneath it and stayed invisible.
  assert.match(source, /import \{ renderModalPortal \} from '\.\.\/\.\.\/utils\/render-modal-portal';/);
  assert.match(source, /\{showCustomerPopover && renderModalPortal\(\s*<div/);
  assert.match(source, /className="fixed inset-0 z-20050 flex items-center justify-center"/);
  // Full-screen blurred backdrop.
  assert.match(source, /absolute inset-0 bg-black\/50 backdrop-blur-md/);

  // The old in-modal layer that hid behind the modal is gone.
  assert.doesNotMatch(source, /\{showCustomerPopover && \(\s*<div/);
  assert.doesNotMatch(source, /z-1200(?![\w.-])/);
});

// Regression contract for the unnamed popover close control (2026-06-21 live QA): the
// customer popover X was an icon-only <button> with no accessible name, so the nested
// dialog exposed a blank "button" in the a11y tree.
test('pickup customer popover close button exposes a localized accessible name', () => {
  // founder 11/11/2026: aria-label names the touch control; no native tooltip.
  // The icon-only X close control carries aria-label from the same close key
  // the parent MenuModal close uses (common.actions.close -> "Κλείσιμο" in Greek).
  assert.match(
    source,
    /onClick=\{\(\) => setShowCustomerPopover\(false\)\}\s*aria-label=\{t\('common\.actions\.close', \{ defaultValue: 'Close' \}\)\}\s*className="liquid-glass-modal-close/,
    'the popover close button must have a localized aria-label',
  );
  // The original unlabeled icon-only close button (blank "button" in the a11y tree) is gone.
  assert.doesNotMatch(
    source,
    /<button onClick=\{\(\) => setShowCustomerPopover\(false\)\} className="liquid-glass-modal-close/,
    'the popover close button must not be an unlabeled icon-only control',
  );
});

test('pickup customer popover close key is translated in every POS locale', () => {
  const localesDir = path.join(process.cwd(), 'src', 'locales');
  const loadLocale = (lng: string): Record<string, any> =>
    JSON.parse(readFileSync(path.join(localesDir, `${lng}.json`), 'utf8'));

  const en = loadLocale('en').common?.actions?.close;
  assert.equal(typeof en, 'string', 'en missing common.actions.close');

  for (const lng of ['en', 'el', 'de', 'fr', 'it', 'sq']) {
    const value = loadLocale(lng).common?.actions?.close;
    assert.equal(typeof value, 'string', `${lng} missing common.actions.close`);
    assert.ok(value.length > 0, `${lng} empty common.actions.close`);
  }
  // Greek (the live UI) must be a real translation, not the English fallback.
  assert.notEqual(loadLocale('el').common.actions.close, en, 'el common.actions.close must be translated');
});

test('hasCustomerInfo counts the current pickup/dine-in chip name or phone (chip shows after saving)', () => {
  const block = source.match(/const hasCustomerInfo = !!\([\s\S]*?\);/);
  assert.ok(block, 'hasCustomerInfo declaration not found');
  assert.match(block[0], /customerChipName \|\| customerChipPhone/);
});

test('customer/table chip label derives from the pickup draft for pickup, selectedCustomer otherwise, with no stale fallback', () => {
  // customerChipName/Phone are orderType-scoped: pickup reads only the locally entered
  // pickup draft, everything else reads only selectedCustomer (e.g. "Table #TB02" for
  // dine-in). Neither branch falls back to the other, so clearing the pickup draft
  // cannot revive a stale selectedCustomer contact.
  assert.match(
    source,
    /const customerChipName = orderType === 'pickup'\s*\n\s*\? pickupCustomerName\.trim\(\) : selectedCustomer\?\.name \|\| '';/,
  );
  assert.match(
    source,
    /const customerChipPhone = orderType === 'pickup'\s*\n\s*\? pickupCustomerPhone\.trim\(\) : selectedCustomer\?\.phone_number \|\| selectedCustomer\?\.phone \|\| '';/,
  );
  // The hasCustomerInfo chip renders the derived chip label, not a raw pickup-only pair.
  assert.match(source, /\{customerChipName \|\| customerChipPhone\}/);
  assert.doesNotMatch(source, /\{pickupCustomerName \|\| pickupCustomerPhone\}/);
});

test('MenuModal header cannot horizontally clip the full/edit modal off the viewport', () => {
  // A flex-shrink-0 title forced the header (and the centered shell) wider than the
  // viewport, so a long edit title pushed the modal off the left edge (clipped title,
  // first category tab, and first product column).

  // Long titles and the edit badge wrap within the bounded first grid column.
  assert.doesNotMatch(source, /liquid-glass-modal-title text-xl shrink-0/);
  assert.match(source, /className="liquid-glass-modal-title text-xl flex flex-wrap items-center gap-2 min-w-0"/);
  // founder 11/11/2026: visible wrapping title, without a native tooltip.
  assert.doesNotMatch(source, /title=\{getModalTitle\(\)\}/);
  assert.match(source, /<span className="whitespace-normal wrap-break-word">\{getModalTitle\(\)\}<\/span>/);
  assert.match(source, /shrink-0 whitespace-normal[\s\S]*?editModeMessage/);

  // The header flex chain can shrink below its content so it never forces the shell wide.
  assert.match(source, /flex flex-col gap-1 px-5 py-2\.5 shrink-0 min-w-0/);
  assert.match(source, /grid grid-cols-\[minmax\(0,1fr\)_auto\] items-center gap-3 w-full min-w-0/);
  assert.match(source, /col-span-2 row-start-2/);

  // The close control is always reachable (never the clipped element).
  assert.match(source, /className="liquid-glass-modal-close shrink-0"/);

  // Both populated states share a bounded, truncating neutral chip in either theme.
  const chipSource = readFileSync(
    path.join(process.cwd(), 'src', 'renderer', 'components', 'menu', 'OrderContextChip.tsx'), 'utf8',
  );
  const chipCss = readFileSync(
    path.join(process.cwd(), 'src', 'renderer', 'components', 'menu', 'order-context-chip.css'), 'utf8',
  );
  assert.equal((source.match(/<OrderContextChip(?:\s|>)/g) ?? []).length, 2);
  assert.match(source, /<OrderContextChip>\s*<span className="truncate">\{selectedCustomer\.name\}/);
  assert.match(source, /<OrderContextChip onClick=\{\(\) => setShowCustomerPopover\(true\)\}>\s*<span className="truncate">/);
  assert.match(chipSource, /order-context-chip--\$\{resolvedTheme\}/);
  assert.match(chipCss, /max-width:\s*16rem/);
  assert.match(chipCss, /\.order-context-chip > span\s*\{[^}]*min-width:\s*0;[^}]*overflow:\s*hidden;[^}]*text-overflow:\s*ellipsis;[^}]*white-space:\s*nowrap/);
  assert.match(chipCss, /background:\s*#f4f5f6;\s*color:\s*#27272a/);
  assert.match(chipCss, /\.order-context-chip--dark\s*\{[^}]*background:\s*#24272b;\s*color:\s*#f4f4f5/);
  assert.doesNotMatch(source, /border-blue-500\/40/);

  // The menu panel keeps its min-w-0/overflow guard so the grid/tabs start in-viewport.
  assert.match(source, /flex-1 flex flex-col min-w-0 min-h-0 overflow-hidden/);
});

test('Escape closes the pickup customer popover only, leaving the parent MenuModal open', () => {
  // The popover renders role="dialog" above the MenuModal, so MenuModal's own
  // LiquidGlassModal Escape handler self-suppresses (isTopMostDialog). Previously the
  // popover had NO Escape handler, so Escape did nothing. This adds the missing close.
  assert.match(source, /role="dialog"/, 'popover must declare role="dialog" to be the topmost dialog');
  assert.match(
    source,
    /if \(!showCustomerPopover\) \{\s*return;\s*\}\s*const onEscape = \(event: KeyboardEvent\) => \{\s*if \(event\.key === 'Escape'\) \{\s*setShowCustomerPopover\(false\);/,
    'Escape must close the customer popover',
  );
  assert.match(source, /window\.addEventListener\('keydown', onEscape\)/);
  assert.match(source, /window\.removeEventListener\('keydown', onEscape\)/);
});

test('LiquidGlassModal Escape is gated on isTopMostDialog so only the topmost overlay closes', () => {
  // The whole fix relies on this: a nested overlay marked role="dialog" becomes the
  // last [role="dialog"], so the parent MenuModal (and the item-customization modal
  // stacking) only acts on Escape when it is itself the topmost dialog.
  const glassSource = readFileSync(
    path.join(process.cwd(), 'src', 'renderer', 'components', 'ui', 'pos-glass-components.tsx'),
    'utf8',
  );
  assert.match(glassSource, /const isTopMostDialog = React\.useCallback\(/);
  assert.match(
    glassSource,
    /document\.querySelectorAll\('\[role="dialog"\]'\)/,
    'topmost detection scans [role="dialog"] elements',
  );
  assert.match(
    glassSource,
    /if \(e\.key !== 'Escape' \|\| !closeOnEscape \|\| !isTopMostDialog\(\)[\s\S]*?\) return/,
    'LiquidGlassModal must ignore Escape unless it is the topmost dialog',
  );
});

// Regression contract for checkout on 2026-07-25: MenuModal closes its glass surface while
// PaymentModal opens. LiquidGlassModal previously wired the same close callback to both the
// backdrop and shell animation-end events. The first event consumed the parent-driven close;
// the second then looked user-driven and closed the whole order/payment flow.
test('LiquidGlassModal settles a close animation from one animation endpoint only', () => {
  const glassSource = readFileSync(
    path.join(process.cwd(), 'src', 'renderer', 'components', 'ui', 'pos-glass-components.tsx'),
    'utf8',
  );
  const liquidGlassModal = glassSource.slice(
    glassSource.indexOf('export const LiquidGlassModal'),
    glassSource.indexOf('LiquidGlassModal.displayName'),
  );
  const animationEndBindings =
    liquidGlassModal.match(/onAnimationEnd=\{handleAnimationEnd\}/g) || [];

  assert.equal(
    animationEndBindings.length,
    1,
    'a single close must not be settled twice by both backdrop and shell animations',
  );
  assert.match(
    liquidGlassModal,
    /event\.target !== event\.currentTarget/,
    'animations bubbling from modal children must not settle the shell close',
  );
});

// The current explicit close dismisses editable new carts without another prompt,
// but must retire their durable draft before clearing UI and preserve pending money.
test('MenuModal X / Escape tombstones editable carts and preserves protected checkout originals', async () => {
  // 1.4.125 (stuck edit): an unsubmitted order correction is dismissed like
  // any editable cart; its kept draft reopened the same edit on every new order.
  for (const editableState of [{}, { editMode: true }]) {
    const editable = makeCloseHarness(editableState);
    await editable.requestClose();
    assert.deepEqual(editable.calls, ['editMode' in editableState ? 'set-aside-edit' : 'clear', 'empty-cart', 'close'], JSON.stringify(editableState));
  }
  const idle = { status: 'ready', error: null, hasSubmission: () => false, supersedesEdit: () => false };
  for (const retained of [{ hasSubmission: () => true }, { supersedesEdit: () => true }]) {
    const editing = makeCloseHarness({ editMode: true, draftPersistence: { ...idle, ...retained, isPending: () => false,
      setAsideEdit: async () => { editing.calls.push('set-aside-edit'); } } });
    await editing.requestClose();
    assert.deepEqual(editing.calls, ['set-aside-edit', 'empty-cart', 'close']);
  }

  for (const protectedState of [
    { isOpen: false },
    { closingDraft: { current: true } },
    { editSubmissionInFlight: { current: true } },
    { checkoutPhase: 'payment' },
    { checkoutPhase: 'finishing' },
    { draftPersistence: { ...idle, error: 'draftSaveFailed', isPending: () => true } },
  ]) {
    const guarded = makeCloseHarness(protectedState);
    await guarded.requestClose();
    assert.deepEqual(guarded.calls, [], JSON.stringify(protectedState));
  }
  for (const resumable of [
    { draftPersistence: { ...idle, isPending: () => true } },
    { editMode: true, draftPersistence: { ...idle, status: 'loaded', isPending: () => true } },
    { editMode: true, draftPersistence: { ...idle, status: 'error', isPending: () => false } },
    // A draft that cannot be hydrated is kept, never waited on forever.
    { editMode: true, draftPersistence: { ...idle, status: 'loaded', error: 'draftSaveFailed', isPending: () => false } },
  ]) {
    const guarded = makeCloseHarness(resumable);
    await guarded.requestClose();
    assert.deepEqual(guarded.calls, ['close'], 'an idle recoverable original is neither cleared nor discarded');
  }
  // Review of PR #335: a close while the saved draft is still loading or not
  // yet hydrated neither closes nor skips the tombstone; it waits for 'ready'.
  for (const status of ['loading', 'loaded']) {
    const waiting = makeCloseHarness({ editMode: true, draftPersistence: { ...idle, status, isPending: () => false } });
    await waiting.requestClose();
    assert.deepEqual(waiting.calls, ['close-pending'], status);
  }
  // 06/12/2026 (held edit ORD-00008): while Retry / Discard of a refused edit is reloading
  // the draft, X / Escape does nothing; it neither closes nor queues a close behind the recovery.
  const recovering = makeCloseHarness({ editMode: true, draftRecoveryInFlight: { current: true },
    draftPersistence: { ...idle, status: 'loading', isPending: () => false } });
  await recovering.requestClose();
  assert.deepEqual(recovering.calls, [], 'a close during held-edit recovery is ignored');
  assert.match(
    source,
    /if \(!closeRequested\) return;[\s\S]*?if \(draftPersistence\.status === 'loading' \|\| \(draftPersistence\.status === 'loaded' && !draftPersistence\.error\)\) return;\s*setCloseRequested\(false\);\s*void requestClose\(\);/,
    'a pending close runs the guarded close once the draft is ready',
  );

  assert.match(
    source,
    /const handleMenuSurfaceClose = useCallback\(\(\) => \{\s*if \(checkoutPhase === 'editing'\) void requestClose\(\);/,
  );
  assert.match(
    source,
    /onClose=\{handleMenuSurfaceClose\}/,
    'LiquidGlassModal must ignore close callbacks from the payment transition',
  );

  assert.match(source, /onClick=\{requestClose\}/, 'the header X must close via the durable guard');
  assert.doesNotMatch(source, /onClose=\{onClose\}/, 'LiquidGlassModal must no longer wire the raw onClose');

  // The success paths still call the raw onClose directly (after clearing the cart), so a
  // saved order/checkout is never blocked by the discard confirmation.
  assert.ok(
    (source.match(/^\s*onClose\(\);\s*$/gm) || []).length >= 2,
    'edit-save and complete-order success paths must still call onClose() directly',
  );
});

test('MenuModal waits for durable dismissal, suppresses a duplicate close, and retains a failed draft', async () => {
  let finishClear!: () => void;
  const pending = new Promise<void>(resolve => { finishClear = resolve; });
  let clearCalls = 0;
  const waiting = makeCloseHarness({ draftPersistence: {
    status: 'ready', error: null, isPending: () => false, hasSubmission: () => false, supersedesEdit: () => false,
    clear: async (completed: boolean) => { assert.equal(completed, false); clearCalls += 1; await pending; },
  } });
  const firstClose = waiting.requestClose();
  await waiting.requestClose();
  assert.equal(clearCalls, 1, 'a second X/Escape cannot start another draft dismissal');
  assert.deepEqual(waiting.calls, [], 'the cart and modal stay intact until durable clear succeeds');
  finishClear();
  await firstClose;
  assert.deepEqual(waiting.calls, ['empty-cart', 'close']);
  assert.equal(waiting.bindings.closingDraft.current, false);

  const failed = makeCloseHarness({ draftPersistence: {
    status: 'ready', error: null, isPending: () => false, hasSubmission: () => false, supersedesEdit: () => false,
    clear: async () => { throw new Error('CAS draft clear failed'); },
  } });
  await failed.requestClose();
  assert.deepEqual(failed.calls, ['error'], 'failure preserves the cart and open modal');
  assert.equal(failed.bindings.closingDraft.current, false, 'a failed dismissal can be retried');
  assert.match(source, /toast\.error\(t\('modals\.menu\.draftDiscardFailed'/);
  assert.doesNotMatch(source, /showDiscardConfirm|handleDiscardOrder/);
  assert.doesNotMatch(source, /window\.confirm/);
});

test('MenuModal discard confirmation copy exists in every POS locale (Greek translated)', () => {
  const localesDir = path.join(process.cwd(), 'src', 'locales');
  const load = (lng: string): Record<string, any> =>
    JSON.parse(readFileSync(path.join(localesDir, `${lng}.json`), 'utf8'));
  const keys = ['title', 'message', 'keepEditing', 'discard'];
  for (const lng of ['en', 'el', 'de', 'fr', 'it', 'sq']) {
    const d = load(lng)?.modals?.menu?.discardOrder ?? {};
    for (const k of keys) {
      assert.equal(typeof d[k], 'string', `${lng} missing modals.menu.discardOrder.${k}`);
      assert.ok(d[k].length > 0, `${lng} empty modals.menu.discardOrder.${k}`);
    }
  }
  const en = load('en').modals.menu.discardOrder;
  const el = load('el').modals.menu.discardOrder;
  const GREEK = new RegExp('[\\u0370-\\u03FF]');
  for (const k of keys) {
    assert.notEqual(el[k], en[k], `el discardOrder.${k} must be translated`);
    assert.match(el[k], GREEK, `el discardOrder.${k} should be Greek`);
  }
});
