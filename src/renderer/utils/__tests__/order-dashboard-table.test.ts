import { describe, expect, it } from 'vitest';
import { formatOccupiedSince, readTableBalance } from '../order-dashboard-table';

describe('order dashboard table display', () => {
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
