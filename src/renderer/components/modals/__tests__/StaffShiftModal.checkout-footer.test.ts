/**
 * Checkout actions sit outside the scrolling cash breakdown. They use an opaque surface in both themes
 * (pos-parity rule: floating checkout actions use an opaque surface). Restaurant simulation 27/11/2026: the footer had
 * no background, so «Αναμενόμενα στο ταμείο 159,30 €» was printed on top of the «Μετρητά σε οδηγούς» rows.
 */
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';

import { describe, expect, it } from 'vitest';

const MODAL = readFileSync(resolve(__dirname, '..', 'StaffShiftModal.tsx'), 'utf8');
const CSS = readFileSync(resolve(__dirname, '..', '..', '..', 'styles', 'glassmorphism.css'), 'utf8');

describe('StaffShiftModal checkout footer', () => {
  it('uses the opaque checkout-foot surface', () => {
    expect(MODAL).toContain("pos-checkout-foot ${cashierClose ? 'shrink-0' : 'absolute inset-x-0 bottom-0 z-20'}");
  });

  it('paints the modal surface behind it, never a transparent layer', () => {
    const rule = CSS.match(/\.pos-checkout-foot\s*\{([^}]*)\}/)?.[1] ?? '';
    expect(rule).toMatch(/background:\s*var\(--modal-surface/);
    const cashier = readFileSync(resolve(__dirname, '..', 'shift-close-glass.css'), 'utf8');
    expect(cashier).toMatch(/\.shift-close-glass \.pos-checkout-foot\s*\{[^}]*background:[^;]*var\(--modal-surface\)/);
  });

  it('keeps room to scroll the last rows above it', () => {
    expect(MODAL).toContain("effectiveMode === 'checkout' && checkoutFooterData && !cashierClose ? 'pb-36' : ''");
  });
});
