import { describe, expect, it } from 'vitest';
import { giftCloseCodeText, readDrawer } from '../StaffShiftGiftClose';

describe('cashier close with a lost POS authorization', () => {
  it('keeps the reauthorization code from the drawer read', () => {
    expect(readDrawer({ success: false, code: 'HOSTED_REAUTH_REQUIRED', error: 'The original cashier must authorize again with their PIN' }))
      .toEqual({ ok: false, code: 'HOSTED_REAUTH_REQUIRED' });
  });

  it.each(['HOSTED_REAUTH_REQUIRED', 'HOSTED_SESSION_EXPIRED'])('prompts for the original cashier PIN for %s', (code) => {
    const text = giftCloseCodeText(code);
    expect(text.key).toBe('modals.staffShift.giftClose.authRequired');
    expect(text.defaultValue).toMatch(/PIN/);
  });

  it('keeps unfamiliar service codes out of staff-facing text', () => {
    const text = giftCloseCodeText('INTERNAL_CLOSE_STATE');
    expect(text.defaultValue).not.toContain('{{code}}');
    expect(text.values).toBeUndefined();
  });
});
