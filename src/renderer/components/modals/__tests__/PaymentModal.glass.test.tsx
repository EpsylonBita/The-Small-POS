import React from 'react';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { formatCurrency } from '../../../utils/format';
import { PaymentModal } from '../PaymentModal';

vi.mock('../../../../lib/ipc-adapter', async importOriginal => ({
  ...await importOriginal<typeof import('../../../../lib/ipc-adapter')>(),
  supportIpc: vi.fn().mockResolvedValue({}),
}));

vi.mock('react-i18next', async importOriginal => ({
  ...await importOriginal<typeof import('react-i18next')>(),
  useTranslation: () => ({
    t: (key: string, fallback?: string | { defaultValue?: string }) =>
      typeof fallback === 'string' ? fallback : fallback?.defaultValue ?? key,
  }),
}));

vi.mock('../../../contexts/i18n-context', () => ({
  useI18n: () => ({ language: 'en', t: (key: string) => key }),
}));

vi.mock('../../../hooks/useFeatures', () => ({
  useFeatures: () => ({ isFeatureEnabled: () => true, isMobileWaiter: false, loading: false }),
}));

vi.mock('../../../hooks/useAcquiredModules', async importOriginal => ({
  ...await importOriginal<typeof import('../../../hooks/useAcquiredModules')>(),
  useAcquiredModules: () => ({ hasModule: () => false }),
}));

// Keep the supplied order currency independent of any current store settings.
const chf = (value: number) => formatCurrency(value, 'CHF').replace(/\s+/g, ' ');

function openPayment(allowTips = false) {
  const onClose = vi.fn();
  const onPaymentComplete = vi.fn().mockResolvedValue(undefined);
  render(
    <PaymentModal
      isOpen
      onClose={onClose}
      orderTotal={24.5}
      currency="CHF"
      onPaymentComplete={onPaymentComplete}
      allowTips={allowTips}
    />,
  );
  const dialog = screen.getByRole('dialog');
  const chooseCash = () => fireEvent.click(screen.getByRole('button', { name: /Cash/ }));
  return { dialog, chooseCash, onClose, onPaymentComplete };
}

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

describe('PaymentModal glass checkout', () => {
  it('keeps the order currency in tips and returns focus to the tip button', async () => {
    const { dialog, onPaymentComplete } = openPayment(true);
    const trigger = screen.getByRole('button', { name: /Add tip/ });
    fireEvent.click(trigger);
    const tip = await screen.findByRole('dialog', { name: 'Add Tip' });
    const tenPercent = screen.getByRole('button', { name: '10%' });
    fireEvent.click(tenPercent);
    expect(tenPercent).toHaveAttribute('aria-pressed', 'true');
    expect(tip.querySelector('.tip-totals')).toHaveTextContent(chf(2.45));
    expect(tip.querySelector('.payment-change-value')).toHaveTextContent(chf(26.95));
    fireEvent.click(screen.getByRole('button', { name: 'Apply Tip' }));
    await waitFor(() => expect(tip).not.toBeInTheDocument());
    expect(trigger).toHaveFocus();
    expect(dialog.querySelector('.payment-total-value')).toHaveTextContent(chf(26.95));
    expect(onPaymentComplete).not.toHaveBeenCalled();
  });

  it('shows the selected CHF preset and exact change, then submits the original cash values once', async () => {
    const { dialog, chooseCash, onPaymentComplete } = openPayment();
    expect(dialog).toHaveClass('payment-glass');
    expect(dialog.querySelector('.payment-total-value')).toHaveTextContent(chf(24.5));
    chooseCash();

    const preset = screen.getByRole('button', { name: formatCurrency(25, 'CHF') });
    const complete = screen.getByRole('button', { name: 'Complete' });
    expect(preset).toHaveClass('payment-cash-preset');
    expect(preset).toHaveAttribute('aria-pressed', 'false');
    expect(complete).toBeDisabled();
    fireEvent.click(preset);
    expect(preset).toHaveAttribute('aria-pressed', 'true');
    expect(dialog.querySelectorAll('.payment-cash-preset[aria-pressed="true"]')).toHaveLength(1);
    expect(screen.getByRole('textbox')).toHaveValue('25,00');
    expect(dialog.querySelector('.payment-change-value')).toHaveTextContent(chf(0.5));
    expect(complete).toBeEnabled();
    expect(onPaymentComplete).not.toHaveBeenCalled();

    fireEvent.click(complete);
    await waitFor(() => expect(onPaymentComplete).toHaveBeenCalledTimes(1));
    expect(onPaymentComplete).toHaveBeenCalledWith(expect.objectContaining({
      method: 'cash', amount: 24.5, cashReceived: 25, change: 0.5,
    }));
  });

  it('handles digit entry and Back without submitting or leaving a preset selected, even with reduced motion', async () => {
    vi.stubGlobal('matchMedia', (media: string) => ({
      matches: media.includes('prefers-reduced-motion'), media,
      addEventListener: vi.fn(), removeEventListener: vi.fn(), addListener: vi.fn(), removeListener: vi.fn(),
    }));
    const { dialog, chooseCash, onClose, onPaymentComplete } = openPayment();
    chooseCash();
    const input = screen.getByRole<HTMLInputElement>('textbox');
    const complete = screen.getByRole('button', { name: 'Complete' });
    const preset = screen.getByRole('button', { name: formatCurrency(25, 'CHF') });
    for (const digit of '2500') {
      fireEvent.input(input, { inputType: 'insertText', data: digit, target: { value: input.value + digit } });
    }
    expect(input).toHaveValue('25,00');
    expect(preset).toHaveAttribute('aria-pressed', 'true');
    expect(complete).toBeEnabled();

    fireEvent.input(input, { inputType: 'deleteContentBackward', target: { value: input.value.slice(0, -1) } });
    expect(input).toHaveValue('2,50');
    expect(preset).toHaveAttribute('aria-pressed', 'false');
    expect(complete).toBeDisabled();
    expect(dialog.querySelector('.payment-change-value')).toHaveTextContent(chf(22));
    expect(dialog.querySelector('.menu-amount-face[data-roll]')).toBeNull();

    fireEvent.click(screen.getByRole('button', { name: 'Back' }));
    await waitFor(() => expect(screen.queryByRole('textbox')).not.toBeInTheDocument());
    chooseCash();
    expect(screen.getByRole('textbox')).toHaveValue('');
    expect(dialog.querySelector('.payment-cash-preset[aria-pressed="true"]')).toBeNull();
    expect(onPaymentComplete).not.toHaveBeenCalled();
    expect(onClose).not.toHaveBeenCalled();
  });
});
