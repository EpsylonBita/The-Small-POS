import React from 'react';
import { render, screen, within } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import { RecoveryPanel } from '../RecoveryPanel';

const { listPoints } = vi.hoisted(() => ({ listPoints: vi.fn() }));
vi.mock('../../../../lib', () => ({ getBridge: () => ({ recovery: { listPoints } }) }));
vi.mock('../../../hooks/usePrivilegedActionConfirmation', () => ({
  usePrivilegedActionConfirmation: () => ({ confirmationModal: null }),
}));
vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (key: string, options?: string | Record<string, string | number>) => {
      if (typeof options === 'string') return options;
      if (key === 'settings.recovery.paymentCounts') return `Payments ${options?.payments}`;
      return options?.defaultValue ?? key;
    },
  }),
}));

const point = (id: string, orders: number, syncBacklog: object) => ({
  id, kind: 'pre_clear_operational_data', createdAt: '2026-12-27T10:00:00Z',
  tableCounts: { orders, order_payments: orders }, syncBacklog,
});

describe('RecoveryPanel recovery point choice', () => {
  it('prefers the newest unsent sales to empty or completed copies and shows their contents', async () => {
    listPoints.mockResolvedValue({ points: [
      point('empty', 0, {}),
      point('finished', 3, { orders: { synced: 3, superseded: 1 } }),
      point('waiting', 2, { orders: { failed: 2 }, payments: { pending: 2 } }),
      point('older', 1, { orders: { pending: 1 } }),
    ] });
    render(<RecoveryPanel />);
    const selected = await screen.findByRole('button', { pressed: true });
    expect(within(selected).getByText('Payments 2')).toBeTruthy();
    expect(within(selected).getByText('settings.recovery.unsentWork')).toBeTruthy();
  });

  it('prefers a populated older copy when older metadata has no queue counts', async () => {
    listPoints.mockResolvedValue({ points: [point('empty', 0, {}), point('old', 2, {})] });
    render(<RecoveryPanel />);
    const selected = await screen.findByRole('button', { pressed: true });
    expect(within(selected).getByText('Payments 2')).toBeTruthy();
  });
});
