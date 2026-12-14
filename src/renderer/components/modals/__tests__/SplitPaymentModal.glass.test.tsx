import React from 'react';
import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { formatCurrency } from '../../../utils/format';
import { SplitPaymentModal } from '../SplitPaymentModal';

const mocks = vi.hoisted(() => ({
  t: (key: string, fallback?: string | { defaultValue?: string }) =>
    typeof fallback === 'string' ? fallback : fallback?.defaultValue ?? key,
  onSplitComplete: vi.fn(),
  bridge: {
    payments: {
      listUnsavedPayments: vi.fn().mockResolvedValue({ success: true, payments: [] }),
      getOrderPayments: vi.fn().mockResolvedValue([]),
      getPaidItems: vi.fn().mockResolvedValue([]),
      getSettlementSnapshot: vi.fn().mockResolvedValue({ unresolvedDirectSale: null }),
      recordPayment: vi.fn(),
    },
    orders: {
      getById: vi.fn().mockResolvedValue({ total_amount: 30, subtotal: 30, discount_amount: 0, tax_amount: 0 }),
    },
    settings: { get: vi.fn().mockResolvedValue(false) },
    ecr: { processPayment: vi.fn() },
  },
}));

vi.mock('../../../../lib', () => ({
  getBridge: () => mocks.bridge, emitCompatEvent: vi.fn(), onEvent: vi.fn(), offEvent: vi.fn(),
}));
vi.mock('../../../../lib/ipc-adapter', async importOriginal => ({
  ...await importOriginal<typeof import('../../../../lib/ipc-adapter')>(),
  supportIpc: vi.fn().mockResolvedValue({}),
}));
vi.mock('../../../contexts/i18n-context', () => ({
  useI18n: () => ({ language: 'en', t: mocks.t }),
}));
vi.mock('react-i18next', async importOriginal => ({
  ...await importOriginal<typeof import('react-i18next')>(),
  useTranslation: () => ({ t: mocks.t }),
}));
vi.mock('../../../hooks/usePaymentPrintPrompt', () => ({
  usePaymentPrintPrompt: () => ({ askForPaymentPrint: vi.fn(), paymentPrintPromptModal: null }),
}));

const button = (name: string) => screen.getByRole('button', { name });
const amount = (name: string) => screen.getByRole('textbox', { name });
const money = (value: number) => formatCurrency(value, 'CHF').replace(/\s+/g, ' ');

async function openSplit(initialTender?: 'card') {
  render(
    <SplitPaymentModal
      isOpen
      onClose={vi.fn()}
      onSplitComplete={mocks.onSplitComplete}
      initialTender={initialTender}
      orderId="split-glass-fixture"
      orderTotal={30}
      currency="CHF"
      allowDiscounts={false}
      items={[
        { name: 'Salad', quantity: 1, totalPrice: 12.5 },
        { name: 'Pasta', quantity: 1, totalPrice: 17.5 },
      ]}
    />,
  );
  await screen.findByRole('button', { name: 'By Amount' });
}

afterEach(() => {
  cleanup();
  expect(mocks.bridge.ecr.processPayment).not.toHaveBeenCalled();
  expect(mocks.bridge.payments.recordPayment).not.toHaveBeenCalled();
  expect(mocks.onSplitComplete).not.toHaveBeenCalled();
});

describe('SplitPaymentModal glass controls', () => {
  it('updates a new person’s share and the remaining amount as items are assigned', async () => {
    await openSplit();
    const dialog = screen.getByRole('dialog');
    const assign = (name: RegExp, person: string) => {
      const picker = screen.getByRole('combobox', { name });
      const option = within(picker).getByRole<HTMLOptionElement>('option', { name: person });
      fireEvent.change(picker, { target: { value: option.value } });
      expect(picker).toHaveDisplayValue(person);
    };
    const summary = dialog.querySelector('.split-payment-summary');
    expect(dialog).toHaveClass('split-payment-glass');
    expect(dialog.querySelector('.split-payment-total')).toHaveTextContent(money(30));
    expect(button('By Amount')).toHaveAttribute('aria-pressed', 'true');
    expect(button('By Items')).toHaveAttribute('aria-pressed', 'false');
    expect(amount('Person 1')).toHaveValue('15,00');
    expect(amount('Person 2')).toHaveValue('15,00');

    fireEvent.click(button('By Items'));
    expect(button('By Items')).toHaveAttribute('aria-pressed', 'true');
    expect(button('By Amount')).toHaveAttribute('aria-pressed', 'false');
    expect(button('Confirm Split')).toBeDisabled();
    fireEvent.click(button('Add Person'));
    expect(screen.getByRole('group', { name: 'Person 3' })).toBeInTheDocument();

    assign(/Salad/, 'Person 3');
    expect(summary).toHaveTextContent(money(12.5));
    expect(summary).toHaveTextContent(money(17.5));

    assign(/Pasta/, 'Person 1');
    expect(summary).toHaveTextContent(money(0));
    expect(button('Confirm Split')).toBeEnabled();

    fireEvent.click(button('By Amount'));
    expect(button('By Amount')).toHaveAttribute('aria-pressed', 'true');
    expect(amount('Person 3')).toHaveValue('12,50');
    expect(amount('Person 1')).toHaveValue('17,50');
    fireEvent.change(amount('Person 3'), { target: { value: '1300' } });
    expect(button('Confirm Split')).toBeDisabled();
  });

  it('switches receipt modes and returns a preselected card portion to cash without charging it', async () => {
    await openSplit('card');
    const method = (name: string) => within(screen.getByRole('group', { name: 'Person 1' })).getByRole('button', { name });
    expect(method('Card')).toHaveAttribute('aria-pressed', 'true');
    expect(method('Cash')).toHaveAttribute('aria-pressed', 'false');
    fireEvent.click(method('Cash'));
    expect(method('Cash')).toHaveAttribute('aria-pressed', 'true');
    expect(method('Card')).toHaveAttribute('aria-pressed', 'false');

    expect(button('All Together')).toHaveAttribute('aria-pressed', 'true');
    expect(button('Separate')).toHaveAttribute('aria-pressed', 'false');
    fireEvent.click(button('Separate'));
    expect(button('All Together')).toHaveAttribute('aria-pressed', 'false');
    expect(button('Separate')).toHaveAttribute('aria-pressed', 'true');
    await waitFor(() => expect(button('Confirm Split')).toBeEnabled());
  });
});
