/**
 * Restaurant simulation 27/11/2026, issue 21: the Main cashier pressed «Λήξη» while a phone shift was still open.
 * The till refused correctly («Κλείστε τις βάρδιες κινητών…»), but the refusal rendered at the top of the scrolling
 * body (y = −65 with the body scrolled 424 px) while the button sits in the sticky footer, so nothing visible
 * happened. The error alert now scrolls itself into view whenever it appears.
 */
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';

import { describe, expect, it } from 'vitest';

const MODAL = readFileSync(resolve(__dirname, '..', 'StaffShiftModal.tsx'), 'utf8');

describe('StaffShiftModal error alert', () => {
  it('holds a ref on the error alert inside the scrolling body', () => {
    expect(MODAL).toMatch(/\{error && <motion\.div key="reveal-38" ref=\{errorAlertRef\} data-testid="staff-shift-error"/);
  });

  // The call is optional (`scrollIntoView?.(`): a host without it (jsdom) still shows the error.
  it('scrolls the alert into view every time an error appears', () => {
    const effect = MODAL.match(/useEffect\(\(\) => \{\s*if \(!error\) return;\s*errorAlertRef\.current\?\.scrollIntoView\?\.\(([^)]*)\);\s*\}, \[error, prefersReducedMotion\]\);/);
    expect(effect).not.toBeNull();
    expect(effect?.[1]).toContain("block: 'nearest'");
    expect(effect?.[1]).toContain("prefersReducedMotion ? 'auto' : 'smooth'");
  });
});
