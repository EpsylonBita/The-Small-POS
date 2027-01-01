import React from 'react';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { RegisterCardNotice } from '../RegisterCardNotice';

const invoke = vi.hoisted(() => vi.fn());
vi.mock('../../../../lib', () => ({ getBridge: () => ({ invoke }) }));
vi.mock('../../../contexts/i18n-context', () => ({
  useI18n: () => ({ t: (key: string, args?: { amount: string }) => args?.amount ?? key }),
}));
vi.mock('../../../utils/format', () => ({ formatCurrency: (amount: number, currency: string) => currency + ' ' + amount.toFixed(2) }));
afterEach(cleanup);

it('restores only the unpaid portion until acknowledgement and never sends a SALE', async () => {
  const reminder = { paymentId: 'remaining', orderNumber: '23', amountCents: 1465, currency: 'EUR' };
  invoke.mockResolvedValueOnce([reminder]).mockRejectedValueOnce(new Error('offline')).mockResolvedValueOnce([]);
  render(<RegisterCardNotice />);
  expect((await screen.findByRole('alert')).textContent).toContain('EUR 14.65');
  fireEvent.click(screen.getByRole('button'));
  await waitFor(() => expect(invoke).toHaveBeenCalledTimes(2));
  expect(screen.getByRole('alert')).toBeInTheDocument();
  fireEvent.click(screen.getByRole('button'));
  await waitFor(() => expect(screen.queryByRole('alert')).toBeNull());
  expect(invoke.mock.calls).toEqual([
    ['payment_register_card_reminders', undefined],
    ['payment_register_card_reminders', 'remaining'],
    ['payment_register_card_reminders', 'remaining'],
  ]);
});
