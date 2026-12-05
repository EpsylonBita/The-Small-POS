import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import path from 'node:path';

const projectRoot = process.cwd();
const editPaymentPath = path.join(projectRoot, 'src', 'renderer', 'components', 'modals', 'EditPaymentMethodModal.tsx');
const cancellationPath = path.join(projectRoot, 'src', 'renderer', 'components', 'modals', 'OrderCancellationModal.tsx');
const editPayment = readFileSync(editPaymentPath, 'utf8');
const cancellation = readFileSync(cancellationPath, 'utf8');

// Touch-first POS glass: both reachable order-edit modals use active/tap feedback only (no hover),
// stay in the semantic palette (no off-theme blue/cyan/...), and keep their LiquidGlassModal title=
// as a component prop (heading) with no native DOM title tooltip.
for (const [name, source] of [
  ['EditPaymentMethodModal', editPayment],
  ['OrderCancellationModal', cancellation],
] as const) {
  test(`${name} is touch-first and on-theme (no hover, no off-theme blue, component-prop title only)`, () => {
    assert.doesNotMatch(source, /hover:/, 'no hover utilities (active tap feedback only)');
    assert.doesNotMatch(source, /group-hover:|dark:hover:/);
    assert.doesNotMatch(
      source,
      /\b(?:bg|text|border|ring|from|to|via)-(?:blue|cyan|indigo|violet|purple|sky|slate)-/,
      'no off-theme blue/cyan/indigo/violet/purple/sky/slate tokens',
    );

    // The only title= is the LiquidGlassModal component prop (heading), not a native DOM tooltip.
    assert.match(source, /<LiquidGlassModal[\s\S]*?title=\{/);
    const titleAttrs = source.match(/\btitle=/g) ?? [];
    assert.equal(titleAttrs.length, 1, 'only the LiquidGlassModal component-prop title= may remain');
  });
}

test('EditPaymentMethodModal: solid save/cancel actions, frosted method cards, yellow selection and neutral disabled save', () => {
  // Save = semantic green primary when enabled.
  assert.match(editPayment, /bg-\(--pos-s-yellow\) active:bg-yellow-500 text-black/);
  assert.doesNotMatch(editPayment, /bg-blue-500/);

  // Disabled save = explicit neutral zinc / white-transparent glass that cannot read blue in light or
  // dark (subtle neutral border + zinc text + disabled cursor). No gray-300/gray-600/slate.
  assert.match(
    editPayment,
    /!hasChanged \|\| isSaving[\s\S]*?bg-zinc-100 text-zinc-400 border border-zinc-200\/80 dark:bg-white\/6 dark:text-zinc-500 dark:border-white\/10 cursor-not-allowed/,
  );
  assert.doesNotMatch(editPayment, /bg-gray-300|dark:bg-gray-600/, 'disabled save must not use the blue-leaning grey tokens');

  // Wave ΣΤ7: Cancel / back is the neutral secondary (red stays for destructive actions only).
  assert.match(editPayment, /border-\(--pos-s-border\) bg-\(--pos-s-surface-2\) text-\(--pos-s-fg\)/);
  assert.doesNotMatch(editPayment, /bg-red-50 text-red-700/);

  // founder 11/11/2026: both methods are frosted tap cards with solid yellow selection.
  assert.match(editPayment, /pos-glass-tap-card liquid-glass-modal-text/);
  assert.match(editPayment, /min-h-touch w-full p-4 rounded-2xl border text-left/);
  assert.match(
    editPayment,
    /selectedMethod === 'card'[\s\S]*?bg-\(--pos-s-sel-bg\) text-\(--pos-s-sel-fg\) border-\(--pos-s-sel-bg\)/,
  );
  // founder 11/11/2026: neutral options sink through the shared tap-card rule.
  const css = readFileSync(path.join(projectRoot, 'src/renderer/styles/glassmorphism.css'), 'utf8');
  assert.match(css, /\.pos-glass-tap-card:is\(:active, \[data-pressed\]\):not\(:disabled\)[\s\S]*?translate: 0 1px/);
  assert.match(editPayment, /selectedMethod === 'cash'[\s\S]*?bg-\(--pos-s-sel-bg\) text-\(--pos-s-sel-fg\) border-\(--pos-s-sel-bg\)/);

  // Touch-safe buttons: rounded smooth, centered, min touch height.
  assert.match(editPayment, /rounded-2xl font-medium flex items-center justify-center min-h-touch(?![\w.-])/); // save
  assert.match(editPayment, /rounded-2xl border font-medium flex items-center justify-center min-h-touch(?![\w.-])/); // cancel
});

test('Round 310: OrderCancellationModal uses unframed footer actions -- red confirm enabled, subdued when disabled, neutral safe close', () => {
  // Actions live in the LiquidGlassModal footer prop (same fixed glass action bar as the newer form modals),
  // not a hand-rolled row inside the scroll body.
  const footerStart = cancellation.indexOf('footer={(');
  assert.notEqual(footerStart, -1, 'OrderCancellationModal must use the LiquidGlassModal footer prop');
  // The footer prop closes before the modal body (the intro paragraph is the first body node).
  const footerEnd = cancellation.indexOf("t('modals.orderCancellation.message'", footerStart);
  assert.ok(footerEnd > footerStart, 'the footer prop must close before the modal body');
  const footer = cancellation.slice(footerStart, footerEnd);

  // founder 11/11/2026: actions sit on the shell, without a footer frame.
  assert.match(footer, /flex gap-3 px-6 pb-5 pt-2/);
  assert.doesNotMatch(footer, /border-t|backdrop-blur|bg-white/);

  // Safe close = neutral secondary glass (visually lighter than the destructive confirm), flex-1 + rounded.
  assert.match(footer, /onClick=\{handleClose\}/);
  assert.match(footer, /liquid-glass-modal-button liquid-glass-modal-secondary flex-1 rounded-xl/);

  // Destructive confirm (evolved with the platform-cancellation round, founder-requested): solid red
  // with white letters when actionable, error-glass otherwise, and disabled until the modal's guard
  // (typed reason, or an official platform reason code for platform orders) is satisfied. Same width
  // (flex-1), rounded, touch-sized.
  assert.match(footer, /onClick=\{handleConfirm\}/);
  assert.match(footer, /disabled=\{!canConfirm\}/);
  assert.match(
    footer,
    /liquid-glass-modal-button flex-1 rounded-xl disabled:opacity-50 disabled:saturate-0 disabled:cursor-not-allowed/,
  );
  assert.match(
    footer,
    /canConfirm\s*\?\s*'bg-red-600! text-white! border-red-600! active:bg-red-700!/,
    'the actionable confirm must go fully red with white letters (tap feedback, not hover)',
  );
  assert.match(footer, /:\s*'liquid-glass-modal-error'/);

  // The old flat solid-red confirm block + its conditional neutral-zinc disabled twin are gone, and no
  // blue-leaning grey tokens slipped in.
  assert.doesNotMatch(cancellation, /bg-red-600 active:bg-red-700 text-white/, 'the flat solid-red confirm block must be gone');
  assert.doesNotMatch(cancellation, /bg-gray-300|dark:bg-gray-600/);
});

test('both order-edit modals preserve LiquidGlassModal title props + business callbacks (visual-only round)', () => {
  // Issue 31 (28/11): the title names the order as its card does («#00001»), so a label that already carries
  // its «#» is not prefixed again.
  assert.match(
    editPayment,
    /title=\{orderNumber \? `\$\{t\('modals\.editPaymentMethod\.title'\)\} - \$\{orderNumber\.includes\('#'\) \? orderNumber : `#\$\{orderNumber\}`\}` : t\('modals\.editPaymentMethod\.title'\)\}/,
  );
  assert.match(cancellation, /title=\{t\('modals\.orderCancellation\.title'\)\}/);

  // Callbacks / handlers preserve the explicit selected-payment identity.
  assert.match(editPayment, /onClick=\{handleSubmit\}/);
  assert.match(editPayment, /onSave\(selectedPaymentId, selectedMethod\)/);
  assert.match(cancellation, /onClick=\{handleConfirm\}/);
  // The confirm ships the composed reason: the official platform code first
  // (platform orders), with any operator note appended after « — ».
  assert.match(cancellation, /await onConfirmCancel\(reason, returnChannel\)/);
});

// --- Round 316 (live QA, Greek/dark): inside OrderCancellationModal the SAFE/dismiss footer button read
// "Ακύρωση" -- the exact same word the modal uses for the destructive cancellation concept -- so cashiers
// could not tell the safe action from the dangerous one. The safe button now uses a dedicated, clearly
// non-destructive key (`keepOrder`, e.g. EN "Keep order"); the reused generic `cancel` key is removed so it
// cannot be re-wired. The red/error destructive confirm ("Confirm Cancel") and every guard
// (disabled-until-reason, reasonRequired toast, maxLength, focus, onConfirmCancel) are unchanged. ---
const localesDir = path.join(projectRoot, 'src', 'locales');
const loadLocale = (lng: string): Record<string, any> =>
  JSON.parse(readFileSync(path.join(localesDir, `${lng}.json`), 'utf8'));
const POS_LOCALES = ['en', 'el', 'de', 'fr', 'it', 'sq'] as const;

test('Round 316: OrderCancellationModal safe button is keep/dismiss copy; red confirm + all guards unchanged', () => {
  // SAFE/dismiss button now reads the dedicated non-destructive key, NOT the reused generic cancel word.
  assert.match(cancellation, /onClick=\{handleClose\}[\s\S]*?\{t\('modals\.orderCancellation\.keepOrder'\)\}/);
  assert.doesNotMatch(
    cancellation,
    /t\('modals\.orderCancellation\.cancel'\)/,
    'the safe button must not reuse the ambiguous orderCancellation.cancel key',
  );

  // Destructive confirm stays red (solid red when actionable, error glass otherwise), keyed to the
  // destructive label, and disabled until the guard is satisfied (typed reason, or an official
  // platform code for platform orders) -- never recolored green/yellow. The green/amber check is
  // scoped to the footer because the modal BODY legitimately uses amber for the platform reason
  // chips (the app's accent for selected state).
  assert.match(cancellation, /onClick=\{handleConfirm\}/);
  assert.match(cancellation, /\{t\('modals\.orderCancellation\.confirm'\)\}/);
  assert.match(
    cancellation,
    /liquid-glass-modal-button flex-1 rounded-xl disabled:opacity-50 disabled:saturate-0 disabled:cursor-not-allowed/,
  );
  assert.match(cancellation, /canConfirm\s*\?\s*'bg-red-600! text-white!/);
  assert.match(cancellation, /:\s*'liquid-glass-modal-error'/);
  assert.match(cancellation, /disabled=\{!canConfirm\}/);
  {
    const footerStart = cancellation.indexOf('footer={(');
    const footerEnd = cancellation.indexOf("t('modals.orderCancellation.message'", footerStart);
    assert.ok(footerStart !== -1 && footerEnd > footerStart, 'footer prop must exist before the body');
    const footer = cancellation.slice(footerStart, footerEnd);
    assert.doesNotMatch(
      footer,
      /bg-(?:green|emerald|yellow|amber|lime)-/,
      'the destructive confirm must not be recolored green/yellow',
    );
  }

  // Cancellation guards/behavior preserved (the confirm ships the composed platform-aware reason).
  assert.match(cancellation, /await onConfirmCancel\(reason, returnChannel\)/);
  assert.match(cancellation, /toast\.error\(t\('modals\.orderCancellation\.reasonRequired'\)\)/);
  assert.match(cancellation, /toast\.error\(t\('modals\.orderCancellation\.platformReasonRequired'\)\)/);
  assert.match(cancellation, /maxLength=\{500\}/);
  assert.match(cancellation, /reasonInputRef\.current\?\.focus\(\)/);
});

test('Round 316: orderCancellation locale parity -- keepOrder present everywhere, Greek safe action is non-destructive', () => {
  for (const lng of POS_LOCALES) {
    const oc = loadLocale(lng).modals?.orderCancellation;
    assert.ok(oc, `${lng} missing modals.orderCancellation`);

    // The dedicated safe-action key exists and is non-empty in every supported locale.
    assert.equal(typeof oc.keepOrder, 'string', `${lng} missing orderCancellation.keepOrder`);
    assert.ok(oc.keepOrder.trim().length > 0, `${lng} empty orderCancellation.keepOrder`);

    // The reused generic cancel key is gone so it cannot be wired back to the safe button.
    assert.equal(oc.cancel, undefined, `${lng} must drop the ambiguous orderCancellation.cancel key`);

    // The destructive confirm label is still present (the destructive concept stays).
    assert.equal(typeof oc.confirm, 'string', `${lng} missing orderCancellation.confirm`);
  }

  // Greek: the safe button must NOT carry the cancellation word stem, while the destructive confirm
  // legitimately still does -- proving only the safe action lost the ambiguous word. The char class
  // [υύ] tolerates the tonos accent (Ακύρωση has ύ; the verb form ακυρώσετε has plain υ), since the /i
  // flag does not strip Greek accents.
  const CANCEL_STEM = /ακ[υύ]ρ/i;
  const el = loadLocale('el').modals.orderCancellation;
  assert.doesNotMatch(el.keepOrder, CANCEL_STEM, 'el safe button must not use the cancellation word (Ακύρωση)');
  assert.match(el.confirm, CANCEL_STEM, 'el destructive confirm should still read as a cancellation');
});
