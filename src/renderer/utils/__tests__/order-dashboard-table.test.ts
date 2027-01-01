import { describe, expect, it } from 'vitest';
import { formatOccupiedSince, readTableBalance, showFinishingTable } from '../order-dashboard-table';
import { transformTableFromAPI } from '../../types/tables';

it('keeps an explicit zero and never reconstructs an unavailable check from a stale total', () => {
  const row = { id: 'table', table_session_id: 'session', unpaid_balance: 0, balance: { outstanding_balance: 30 } };
  expect(transformTableFromAPI(row as any).unpaidBalance).toBe(0);
  const unknown = transformTableFromAPI({ ...row, unpaid_balance: 30, balance: null, balance_unavailable: true } as any);
  expect(unknown.unpaidBalance).toBeUndefined();
  expect(unknown.balanceUnavailable).toBe(true);
});

describe('order dashboard table display', () => {
  it('retains paid tables awaiting service or release until the session closes', () => {
    const table = { tableSessionId: 'session', status: 'occupied', unpaidBalance: 0,
      balance: { order_total: 30, paid_total: 30, outstanding_balance: 0, payment_status: 'paid', order_status: 'preparing' } }
    expect(showFinishingTable(table as any)).toBe(true)
    expect(showFinishingTable({ ...table, balance: { ...table.balance, order_status: 'completed' } } as any)).toBe(true)
    expect(showFinishingTable({ status: 'available' } as any)).toBe(false)
  })

  it('does not show an elapsed time for missing or invalid timestamps', () => {
    expect(formatOccupiedSince(null, 1000)).toBeNull();
    expect(formatOccupiedSince('invalid', 1000)).toBeNull();
  });

  it('shows elapsed whole minutes and clamps negative clock differences', () => {
    const start = '2026-12-16T11:01:00Z';
    const now = Date.parse(start);
    expect(formatOccupiedSince(start, now - 1000)).toMatch(/ · 0m$/);
    expect(formatOccupiedSince(start, now + 3_780_999)).toMatch(/ · 1h 3m$/);
  });

  it('keeps an explicit zero and respects the provided totals', () => {
    expect(readTableBalance({
      unpaidBalance: 0,
      balance: { order_total: 40, outstanding_balance: 10, paid_total: 35, tip_total: 2 },
    })).toEqual({ total: 40, paid: 35, due: 0, tips: 2 });
  });

  it('uses the outstanding balance when no table override is present', () => {
    expect(readTableBalance({ balance: { order_total: 40, outstanding_balance: 15 } }))
      .toEqual({ total: 40, paid: 25, due: 15, tips: 0 });
    expect(readTableBalance({})).toEqual({ total: 0, paid: 0, due: 0, tips: 0 });
  });
});
