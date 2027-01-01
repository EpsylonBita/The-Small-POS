import { expect, it } from 'vitest';
import type { TFunction } from 'i18next';
import { registerCardTipMessage } from '../../../lib/payment-integrity';

it('identifies the unsent paired card tip for a manual charge', () => {
  const t = ((key: string) => key) as unknown as TFunction;
  const fiscalCheckout = { skipped: true, approved: false, errorKey: 'orderDashboard.registerCardTip' };
  expect(registerCardTipMessage({ success: true, fiscalCheckout }, t)).toBe('orderDashboard.registerCardTip');
  expect(registerCardTipMessage({ success: true }, t)).toBeNull();
  expect(registerCardTipMessage({ success: true, fiscalCheckout: { ...fiscalCheckout, approved: true } }, t)).toBeNull();
});
