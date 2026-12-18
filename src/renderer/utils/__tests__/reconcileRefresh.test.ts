import { describe, expect, it } from 'vitest';
import type { Order } from '../../../shared/types/orders';
import { reconcileRefresh } from '../reconcileRefresh';

const now = Date.parse('2026-12-13T12:00:00Z');
function order(id: string, extra: Partial<Order> = {}): Order {
  return {
    id, status: 'pending', created_at: new Date(now - 31_000).toISOString(),
    ...extra,
  } as Order;
}

describe('background ledger refresh', () => {
  it('preserves the first local cancellation across conflicting aliases without replacing fetched data', () => {
    const cancelled = order('local', { status: 'cancelled', order_number: 'A', updated_at: 'local-time' });
    const sameId = order('remote');
    const server = order('remote', { orderNumber: 'A', totalAmount: 12 });
    const { effectiveFetchedOrders } = reconcileRefresh([cancelled, sameId], [server], now);
    expect(effectiveFetchedOrders).toEqual([{ ...server, status: 'cancelled', updatedAt: 'local-time' }]);
    expect(reconcileRefresh([sameId, cancelled], [server], now).effectiveFetchedOrders[0]).toBe(server);
    expect(server.status).toBe('pending');
  });

  it('uses a linked remote id, does not match missing aliases and respects a confirmed server cancellation', () => {
    const local = order('one', { status: 'cancelled', supabase_id: 'linked' });
    const reply = order('two', { supabase_id: 'linked' });
    const unrelated = order('three');
    const confirmed = order('one', { status: 'cancelled' });
    const rows = reconcileRefresh([local], [reply, unrelated, confirmed], now).effectiveFetchedOrders;
    expect(rows[0].status).toBe('cancelled');
    expect(rows[1]).toBe(unrelated);
    expect(rows[2]).toBe(confirmed);
  });

  it('keeps only unmatched recent arrivals, excluding the thirty-second boundary', () => {
    const created_at = new Date(now - 29_999).toISOString();
    const fresh = order('keep', { created_at });
    const rows = [
      fresh, order('expire', { created_at: new Date(now - 30_000).toISOString() }),
      order('alias', { created_at, orderNumber: 'F' }),
      order('remote', { created_at, supabase_id: 'S' }),
      order('known', { created_at }),
    ];
    const server = order('known', { order_number: 'F', supabase_id: 'S' });
    expect(reconcileRefresh(rows, [server], now).preservedOrders).toEqual([fresh]);
  });

  it('reads identifiers linearly even with reversed results', () => {
    let reads = 0;
    const rows = Array.from({ length: 1500 }, (_, i) => ({
      ...order(String(i)), get orderNumber() { reads++; return String(i); },
    }));
    const result = reconcileRefresh(rows, rows.slice().reverse(), now);
    expect(result.effectiveFetchedOrders).toHaveLength(rows.length);
    expect(reads).toBeLessThanOrEqual(rows.length * 4);
  });
});
