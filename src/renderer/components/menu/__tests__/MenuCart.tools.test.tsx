import React from 'react';
import { cleanup, fireEvent, render, screen, within } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { MenuCart } from '../MenuCart';

const { scan } = vi.hoisted(() => ({ scan: vi.fn(async () => {}) }));

vi.mock('react-i18next', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react-i18next')>();
  const t = (key: string, fallback?: string | { defaultValue?: string }) =>
    typeof fallback === 'string' ? fallback : fallback?.defaultValue ?? key;
  return { ...actual, useTranslation: () => ({ t }) };
});
vi.mock('../../../contexts/i18n-context', () => ({
  useI18n: () => ({ language: 'en', t: (key: string) => key }),
}));
vi.mock('../../../contexts/barcode-scanner-context', () => ({ useOnBarcodeScan: vi.fn() }));
vi.mock('../../../hooks/useLoyaltyReader', () => ({
  useLoyaltyReader: () => ({ start: scan, stop: vi.fn() }),
}));
vi.mock('../../../../lib', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../../../../lib')>()),
  getBridge: () => ({}),
}));

function mountCart(props: Partial<React.ComponentProps<typeof MenuCart>>) {
  return render(
    <MenuCart
      cartItems={[{ id: 'line', name: 'Lunch', quantity: 1, price: 24, totalPrice: 24 }]}
      onUpdateCart={vi.fn()}
      onCheckout={vi.fn()}
      orderType="pickup"
      {...props}
    />,
  );
}

afterEach(cleanup);

it('keeps reductions available but prevents increases after expiry', () => {
  const onUpdateCart = vi.fn();
  mountCart({ reductionsOnly: true, onAddManualItem: vi.fn(), onUpdateCart, cartItems: [{ id: 'line', name: 'Meal', quantity: 2, price: 10, totalPrice: 20 }] });
  expect(screen.queryByRole('button', { name: 'Manual Item' })).toBeNull();
  fireEvent.click(screen.getByText('+'));
  expect(onUpdateCart).not.toHaveBeenCalled();
  fireEvent.click(screen.getByText('−'));
  expect(onUpdateCart).toHaveBeenCalledWith([expect.objectContaining({ quantity: 1 })]);
});

it('portals the coupon over the cart, returns focus after scanning and applies a normalized code', () => {
  const onApplyCoupon = vi.fn();
  const { container } = mountCart({ onApplyCoupon });
  fireEvent.click(screen.getByRole('button', { name: 'Coupon' }));
  const dialog = screen.getByRole('dialog', { name: 'Coupon' });
  expect(container).not.toContainElement(dialog);
  const field = within(dialog).getByRole('textbox', { name: 'Coupon code' });
  expect(within(dialog).getByRole('button', { name: 'Apply' })).toBeDisabled();
  fireEvent.click(within(dialog).getByRole('button', { name: 'Scan' }));
  expect(scan).toHaveBeenCalledOnce();
  expect(field).toHaveFocus();
  fireEvent.change(field, { target: { value: ' demo25 ' } });
  fireEvent.keyDown(field, { key: 'Enter' });
  expect(onApplyCoupon).toHaveBeenCalledWith('DEMO25');
});

it('keeps discount limits and cents input when switching the dashboard tabs', () => {
  const onManualDiscountChange = vi.fn();
  mountCart({ onManualDiscountChange, maxDiscountPercentage: 30 });
  fireEvent.click(screen.getByRole('button', { name: 'menu.cart.discount' }));
  const picker = within(screen.getByRole('dialog', { name: 'Apply Discount' }));
  expect(picker.getByRole('button', { name: '40%' })).toBeDisabled();
  const ten = picker.getByRole('button', { name: '10%' });
  fireEvent.click(ten);
  expect(ten).toHaveAttribute('aria-pressed', 'true');
  const amount = picker.getByLabelText('Manual discount');
  fireEvent.change(amount, { target: { value: '50' } });
  expect(picker.getByRole('button', { name: 'Apply discount' })).toBeDisabled();
  fireEvent.keyDown(amount, { key: 'Enter' });
  expect(onManualDiscountChange).not.toHaveBeenCalled();
  fireEvent.click(picker.getByRole('tab', { name: 'Fixed' }));
  const fixed = picker.getByRole('textbox', { name: 'Discount amount' });
  fireEvent.change(fixed, { target: { value: '450' } });
  fireEvent.keyDown(fixed, { key: 'Enter' });
  expect(onManualDiscountChange).toHaveBeenCalledWith('fixed', 4.5);
  expect(screen.queryByRole('dialog')).toBeNull();
});

it('adds a named manual item in cents and collapses the inline controls', () => {
  const onAddManualItem = vi.fn();
  mountCart({ onAddManualItem });
  const toggle = screen.getByRole('button', { name: 'Manual Item' });
  fireEvent.click(toggle);
  expect(toggle).toHaveAttribute('aria-expanded', 'true');
  const add = screen.getByRole('button', { name: 'Add' });
  expect(add).toBeDisabled();
  fireEvent.change(screen.getByLabelText('Item name (optional)'), { target: { value: ' Salad ' } });
  fireEvent.change(screen.getByLabelText('Price'), { target: { value: '450' } });
  fireEvent.click(add);
  expect(onAddManualItem).toHaveBeenCalledWith(4.5, 'Salad');
  expect(toggle).toHaveAttribute('aria-expanded', 'false');
});
