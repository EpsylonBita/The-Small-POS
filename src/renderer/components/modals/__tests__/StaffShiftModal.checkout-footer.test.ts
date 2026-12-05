/**
 * The shift checkout footer floats over the scrolling cash breakdown. It must be an opaque surface in both themes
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
    expect(MODAL).toMatch(/data-testid="staff-checkout-footer"\s+className="pos-checkout-foot [^"]*absolute/);
  });

  it('paints the modal surface behind it, never a transparent layer', () => {
    const rule = CSS.match(/\.pos-checkout-foot\s*\{([^}]*)\}/)?.[1] ?? '';
    expect(rule).toMatch(/background:\s*var\(--modal-surface/);
  });

  it('keeps room to scroll the last rows above it', () => {
    expect(MODAL).toContain("effectiveMode === 'checkout' && checkoutFooterData ? 'pb-36' : ''");
  });
});
