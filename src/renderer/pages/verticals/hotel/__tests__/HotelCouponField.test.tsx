import React from 'react';
import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { HotelCouponField } from '../HotelCouponField';

const validate = vi.hoisted(() => vi.fn());
vi.mock('../../../../../lib', () => ({ isBrowser: () => false, getBridge: () => ({ branchData: { validateCoupon: validate } }) }));
vi.mock('../../../../../lib/i18n', () => ({ default: { language: 'en' } }));
vi.mock('react-i18next', () => ({ useTranslation: () => ({ t: (key: string) => key }) }));
vi.mock('../../../../contexts/barcode-scanner-context', () => ({ useOnBarcodeScan: vi.fn() }));
vi.mock('../../../../hooks/useLoyaltyReader', () => ({ useLoyaltyReader: () => ({ start: vi.fn() }) }));
vi.mock('../../../../components/ui/pos-glass-components', () => ({
  LiquidGlassModal: ({ children, footer }: any) => <div>{children}{footer}</div>,
}));
vi.mock('../../../../components/OrderTabsBar', () => ({ DashboardTabStrip: vi.fn() }));
afterEach(cleanup);

it('looks up the sale code locally and removes it without redeeming it', async () => {
  validate.mockResolvedValue({ success: true, data: { valid: true, coupon: { id: 'coupon', code: 'ROOM10', discount_type: 'percentage', discount_value: 10 } } });
  const changed = vi.fn();
  render(<HotelCouponField amount={127} branchId="branch" onChange={changed} />);
  expect(validate).not.toHaveBeenCalled();
  fireEvent.click(screen.getByText('menu.cart.couponButton'));
  fireEvent.change(screen.getByLabelText('menu.cart.couponPlaceholder'), { target: { value: 'room10' } });
  fireEvent.click(screen.getByText('menu.cart.applyCoupon'));
  expect(await screen.findByText('ROOM10')).toBeVisible();
  expect(validate).toHaveBeenCalledWith({ code: 'ROOM10', order_total: 127, branch_id: 'branch' });
  expect(changed).toHaveBeenLastCalledWith('coupon');
  fireEvent.click(screen.getByText('common.remove'));
  expect(changed).toHaveBeenLastCalledWith(undefined);
  expect(validate).toHaveBeenCalledTimes(1);
});
