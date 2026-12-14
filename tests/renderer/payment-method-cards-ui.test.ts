import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import path from 'node:path';
import { createElement, type ComponentType } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import * as paymentModalModule from '../../src/renderer/components/modals/PaymentModal';

const source = readFileSync(
  path.join(process.cwd(), 'src', 'renderer', 'components', 'modals', 'PaymentModal.tsx'),
  'utf8',
);
const glassSource = readFileSync(
  path.join(process.cwd(), 'src', 'renderer', 'styles', 'glassmorphism.css'),
  'utf8',
);

test('cash, card, and split options share the same raised visual contract with distinct accents', () => {
  assert.match(source, /type AccentedPaymentOption = 'cash' \| 'card' \| 'split';/);
  assert.match(source, /option: 'payment-option-cash active:scale-\[0\.98\]'/);
  assert.match(source, /icon: 'payment-option-cash-icon'/);
  assert.match(source, /option: 'payment-option-card active:scale-\[0\.98\]'/);
  assert.match(source, /icon: 'payment-option-card-icon'/);
  assert.match(source, /option: 'payment-option-split active:scale-\[0\.98\]'/);
  assert.match(source, /icon: 'payment-option-split-icon'/);
  assert.match(source, /const cashVisualClasses = getPaymentOptionVisualClasses\(/);
  assert.match(source, /\$\{cashVisualClasses\.option\}/);
  assert.match(source, /\$\{cashVisualClasses\.icon\}/);
  for (const method of ['cash', 'card', 'split']) {
    assert.match(
      glassSource,
      new RegExp(`button\\.payment-option-${method} \\{[\\s\\S]*?box-shadow:`),
      `${method} should use the same raised-card depth contract`,
    );
  }
});

test('tip action renders the icon directly without a square icon wrapper', () => {
  // Founder 31/10: the green icon stays; the «+» is a real button shape (it was a bare character).
  assert.match(
    source,
    /<span className="flex items-center gap-3">\s*<HandCoins className="h-6 w-6 shrink-0 text-emerald-500 dark:text-emerald-300" aria-hidden="true" \/>/,
  );
  assert.match(source, /<Plus className="h-5 w-5" \/>/);
  assert.doesNotMatch(
    source,
    /<span className="rounded-xl bg-emerald-500\/15 p-2">\s*<HandCoins/,
  );
});

test('payment method labels fit without clipping or per-letter Greek breaks', () => {
  // Long single-token labels such as the Greek split label need fixed compact text.
  assert.match(
    source,
    // Founder 31/10: sentence case (Greek capitals drop the accents), one size up.
    /const paymentMethodLabelBaseClass =\s*\n\s*'w-full text-center text-base font-bold leading-tight tracking-normal hyphens-none whitespace-normal transition-colors duration-300';/,
    'payment labels should use compact, centered, non-breaking styling',
  );

  const fittedLabelUsages = source.match(/paymentMethodLabelBaseClass/g);
  assert.equal(
    fittedLabelUsages?.length,
    7,
    'the shared payment label class should be defined once and used by all six labels, including Gift and TWINT',
  );

  assert.doesNotMatch(
    source,
    /uppercase[^\n]*wrap-break-word/,
    'payment labels must not use wrap-break-word',
  );
  assert.doesNotMatch(
    source,
    /className=\{`text-2xl font-bold tracking-wide uppercase transition-colors duration-300/,
    'no payment label should keep the old single-line non-wrapping styling',
  );
});

test('payment method cards use moderate padding so labels fit the md-width modal', () => {
  assert.match(
    source,
    /const paymentOptionPaddingClass = paymentOptionCount === 3 \? 'p-4' : 'p-6';/,
    'three-option payment grids should use smaller card padding',
  );

  const paddingUsages = source.match(/paymentOptionPaddingClass/g);
  assert.equal(
    paddingUsages?.length,
    7,
    'the shared payment card padding class should be defined once and used by all six cards, including Gift and TWINT',
  );

  assert.doesNotMatch(
    source,
    /justify-center p-10 rounded-2xl/,
    'the oversized p-10 padding that squeezed long labels should be gone',
  );
});

test('payment method grid keeps card columns wide enough for localized labels', () => {
  assert.match(
    source,
    /paymentOptionCount >= 4\s*\n\s*\? 'grid-cols-2'/,
    'four payment options should stay in two columns inside the md-width modal',
  );
  assert.doesNotMatch(
    source,
    /xl:grid-cols-4/,
    'four payment options must not be squeezed into four columns in this modal',
  );
  assert.match(
    source,
    /const paymentGridGapClass = paymentOptionCount === 3 \? 'gap-4' : 'gap-6';/,
    'three-option payment grids should use the roomier gap',
  );
});

test('cash input keeps the light-theme surface neutral and reserves color for high-contrast state accents', () => {
  const getCashInputVisualClasses = (
    paymentModalModule as unknown as {
      getCashInputVisualClasses?: (hasEnoughCash: boolean) => Record<string, string>;
    }
  ).getCashInputVisualClasses;

  assert.equal(
    typeof getCashInputVisualClasses,
    'function',
    'PaymentModal should expose the cash-input visual contract used by the rendered controls',
  );

  const enoughCash = getCashInputVisualClasses!(true);
  const shortCash = getCashInputVisualClasses!(false);

  // founder 11/11/2026: neutral panels and fields use the shared frost, preserving payment state colours.
  assert.equal(enoughCash.quickAmountsPanel, 'payment-presets');
  assert.equal(enoughCash.quickAmountIdle, 'pos-glass-field');
  assert.doesNotMatch(enoughCash.quickAmountsPanel, /green|emerald/);

  // Wave ΣΤ7: the chosen quick amount is the kit selection (dark in light, white in dark), not yellow.
  assert.match(enoughCash.quickAmountSelected, /bg-\(--pos-s-sel-bg\) text-\(--pos-s-sel-fg\)/);
  assert.doesNotMatch(enoughCash.quickAmountSelected, /yellow/);

  assert.equal(enoughCash.cashInput, 'liquid-glass-modal-input pos-glass-field min-h-touch');
  assert.doesNotMatch(enoughCash.cashInput, /border-green|bg-green/);

  assert.equal(enoughCash.summary, 'pos-glass-form-card');
  assert.equal(enoughCash.summaryDivider, 'payment-coins');
  assert.doesNotMatch(enoughCash.summary, /bg-green|bg-emerald/);
  // Founder 31/10 («δε μου αρέσει που έβγαλες τα χρώματα»): the change keeps its green.
  assert.match(enoughCash.changeTone, /text-emerald-700/);
  // Wave ΣΤ7: «Ολοκλήρωση» is the kit modal primary (yellow), never a green fill.
  assert.equal(enoughCash.completeButton, 'pos-modal-primary');
  assert.doesNotMatch(enoughCash.completeButton, /emerald|green/);
  assert.equal(shortCash.summary, 'pos-glass-form-card');
  assert.match(shortCash.changeTone, /text-red-700/);
});

test('suggested-change chips keep one visual contract for English, Greek, and every formatted locale', () => {
  const CashChangeChip = (
    paymentModalModule as unknown as {
      CashChangeChip?: ComponentType<{
        item: { value: number; count: number; type: 'bill' | 'coin' };
        formattedValue: string;
      }>;
    }
  ).CashChangeChip;

  assert.equal(
    typeof CashChangeChip,
    'function',
    'PaymentModal should render denominations through one locale-independent chip component',
  );

  const item = { value: 20, count: 1, type: 'bill' as const };
  const englishMarkup = renderToStaticMarkup(
    createElement(CashChangeChip!, { item, formattedValue: '€20.00' }),
  );
  const greekMarkup = renderToStaticMarkup(
    createElement(CashChangeChip!, { item, formattedValue: '20,00 €' }),
  );
  const chipClass = (markup: string): string =>
    markup.match(/^<span class="([^"]+)"/)?.[1] ?? '';

  assert.equal(chipClass(greekMarkup), chipClass(englishMarkup));
  assert.match(chipClass(englishMarkup), /min-h-8/);
  assert.match(chipClass(englishMarkup), /whitespace-nowrap/);
  // founder 11/11/2026: denomination chips have neutral frost and theme-safe text in every locale.
  assert.equal(chipClass(englishMarkup), 'pos-glass-form-card inline-flex min-h-8 items-center gap-1.5 whitespace-nowrap rounded-full! px-2.5! py-1! text-xs font-semibold liquid-glass-modal-text');
  assert.match(englishMarkup, /€20\.00/);
  assert.match(greekMarkup, /20,00 €/);
});

// founder 11/11/2026: retain the payment-card kit and semantic colours while frosting the remaining content.
test('payment frost keeps checkout actions visible and tender lifecycles immediate', () => {
  assert.equal(source.match(/className="payment-glass-footer flex gap-3"/g)?.length, 2);
  const styles = readFileSync(path.join(process.cwd(), 'src/renderer/components/modals/payment-glass.css'), 'utf8');
  assert.match(styles, /\.payment-glass-footer button\.pos-modal-primary:enabled\s*\{[^}]*var\(--pos-glass-gold\)/);
  assert.match(styles, /prefers-reduced-motion: no-preference/);
  assert.match(source, /\[&>\.liquid-glass-modal-header\]:border-b-0!/);
  assert.match(source, /pos-glass-tap-card min-h-touch flex flex-col items-center justify-center/);
  assert.match(source, /duration: reduceMotion \? 0 : 0\.24, ease: \[0\.2, 0\.8, 0\.2, 1\]/);
  assert.match(source, /animate: \{ opacity: 1, height: 'auto', y: 0, overflow: 'visible' \}/);
  assert.match(source, /<AnimatePresence initial=\{false\}>/);
  assert.doesNotMatch(source, /border-t\s|hover:|<[a-z][^>]*\stitle=/);
  assert.match(source, /currentStep === 'twint' && twintConfiguration && \(\s*<TwintManualQrTender/);
  assert.match(source, /currentStep === 'gift' && existingOrder && \(\s*<GiftCardTender/);
});
